//! Anti-drift ratchets, through the guard (`mdkg guard`, mdkg-api's
//! `guard` module): product code starts a process, or waits on a timer,
//! only at the sites the repository's `guard/spawn-allowlist.toml` and
//! `guard/timer-allowlist.toml` name, and the CLI modules holding op logic
//! are those `guard/cli-op-modules.txt` lists. Each rule has one
//! implementation, the guard's; these tests run its checks and exercise
//! them with planted source and manifest changes.
//!
//! To see the sites as the scan finds them: `cargo nextest run -p mdkg
//! --test drift --run-ignored only --no-capture print_sites`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

use mdkg_api::guard::ratchet::{compare, op_logic_modules, thin_cli};
use mdkg_api::guard::scan::{
    BUILD_PATH, PROCESS, RAW_SPAWN, SPAWN, Site, TIMER, file_sites, file_sites_in, mask, sites,
    strip_tests,
};
use mdkg_api::guard::{self, Check};

fn top() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the workspace")
}

/// This repository's guard.toml enables every check, so `mdkg guard` runs
/// each rule these tests hold, against the same baselines.
#[test]
fn guard_toml_enables_every_check() {
    let config = guard::Config::load(&top()).expect("guard.toml");
    for check in Check::ALL {
        assert!(
            config.checks.contains(&check),
            "guard.toml doesn't enable {}",
            check.name()
        );
    }
}

#[test]
fn interim_guard_rejects_unlisted_expired_and_stale_markers() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    let source = dir.join("crates/x/src/a.rs");
    let list = dir.join("guard/interim.toml");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"interim\"]\n",
    )
    .unwrap();
    let successor = "task-01a2119e-ad38-7183-8317-495d8012c8be";
    let marker = format!("until WALKER ({successor})");
    fs::write(&source, format!("pub fn walk() {{}} // {marker}\n")).unwrap();
    fs::write(&list, "").unwrap();
    let violations = || guard::check(&dir, Check::Interim, None).unwrap().unwrap();
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].line, Some(1));
    assert!(found[0].message.contains("unlisted"), "{found:?}");

    let row = |expires| {
        format!(
            "[[interim]]\nfile = \"crates/x/src/a.rs\"\nmarker = \"{marker}\"\n\
         owner = \"task-01a21021-1a04-73e1-8bec-0c92d5004fe9\"\nsuccessor = \"{successor}\"\nexpires = {expires}\n"
        )
    };
    fs::write(&list, row("2000-01-01")).unwrap();
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("expired"), "{found:?}");

    fs::write(&list, row("2099-01-01")).unwrap();
    assert!(violations().is_empty());
    fs::write(
        &source,
        format!(
            "const NOTE: &str = r#\"{marker}\"#;\n#[cfg(test)] mod tests {{\n// until task-2\n}}\n"
        ),
    )
    .unwrap();
    assert!(violations().is_empty());
    fs::write(&source, "pub fn walk() {}\n").unwrap();
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("marker is gone"), "{found:?}");
}

#[test]
fn guard_rejects_a_template_body_as_a_row_owner() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    let successor = "task-01a2119e-ad38-7183-8317-495d8012c8be";
    let template = include_str!("../../mdkg-graph/bundled/default/task.md");
    let body = template.splitn(3, "---").nth(2).unwrap();
    fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
    fs::write(
        dir.join(".mdkg/config.json"),
        r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-000000000000"}"#,
    )
    .unwrap();
    fs::write(
        dir.join(".mdkg/work/owner.md"),
        format!("---\nid: {successor}\ntype: task\ntitle: Owner\nstatus: todo\ncreated: 2026-11-25T00:00:00.000Z\nupdated: 2026-11-25T00:00:00.000Z\n---{body}"),
    )
    .unwrap();
    fs::write(
        dir.join("guard/git-spawn-budgets.toml"),
        format!("[[budget]]\ncommand = \"list\"\nceiling = 0\nreason = \"r\"\nowner = \"{successor}\"\nexpires = 2099-01-01\n"),
    )
    .unwrap();
    let violations = guard::check(&dir, Check::GitSpawnBudgets, None)
        .unwrap()
        .unwrap();
    assert!(
        violations
            .iter()
            .any(|d| d.message.contains("bundled task template") && d.message.contains(successor)),
        "{violations:?}"
    );
}

#[test]
fn clippy_expect_guard_pairs_each_attribute_with_one_row() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    let source = dir.join("crates/x/src/a.rs");
    let list = dir.join("guard/clippy-expect.toml");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"clippy-expect\"]\n",
    )
    .unwrap();
    let attr = "#[expect(\n    clippy::disallowed_methods,\n    reason = \"one configuration entry point\"\n)]";
    fs::write(&source, format!("{attr}\npub fn run() {{}}\n")).unwrap();
    fs::write(&list, "").unwrap();
    let violations = || {
        guard::check(&dir, Check::ClippyExpect, None)
            .unwrap()
            .unwrap()
    };
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("has no guard row"), "{found:?}");

    fs::write(
        &list,
        "[[expect]]\nfile = \"crates/x/src/a.rs\"\nreason = \"one configuration entry point\"\npermanent = \"fixture\"\n",
    )
    .unwrap();
    assert!(violations().is_empty());
    fs::write(&source, "pub fn run() {}\n").unwrap();
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("has no #[expect]"), "{found:?}");

    let attr = "#[expect(clippy::disallowed_methods, reason = \"Command::new: fixture\")]";
    fs::write(&source, format!("{attr}\npub fn run() {{}}\n")).unwrap();
    fs::write(&list, "").unwrap();
    let spawn = dir.join("guard/spawn-allowlist.toml");
    fs::write(
        &spawn,
        "[[site]]\nfile = \"crates/x/src/a.rs\"\nfunctions = { run = 1 }\nreason = \"fixture\"\npermanent = \"fixture\"\nclippy = [\"Command::new: fixture\"]\n",
    )
    .unwrap();
    assert!(violations().is_empty());
    fs::write(&source, "pub fn run() {}\n").unwrap();
    let found = violations();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].message.contains("has no #[expect]"), "{found:?}");
}

/// This repository's test-path rules, from its guard.toml.
fn tests() -> Vec<mdkg_format::glob::Glob> {
    guard::Config::load(&top()).expect("guard.toml").tests
}

/// The guard's check `check` on this repository: what's wrong.
fn ratchet(check: Check) -> Vec<String> {
    guard::check(&top(), check, None)
        .unwrap_or_else(|e| panic!("{}: {e}", check.name()))
        .expect("a check that needs no measurement")
        .into_iter()
        .map(|v| v.message)
        .collect()
}

#[test]
fn product_code_starts_processes_only_at_allowlisted_sites() {
    let wrong = ratchet(Check::SpawnAllowlist);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn product_clippy_expectations_match_the_guard_ledger() {
    let wrong = guard::check(&top(), Check::ClippyExpect, None)
        .expect("Clippy expectation check")
        .expect("a check that needs no measurement");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_public_export_keeps_the_cargo_deny_baseline() {
    let wrong = ratchet(Check::DenyExceptions);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    let path = top().join("scripts/export-public.policy");
    let policy = match fs::read_to_string(&path) {
        Ok(policy) => policy,
        // Public trees have already had their export policy applied.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("{}: {error}", path.display()),
    };
    let mut keep = policy
        .lines()
        .skip_while(|line| *line != "[keep]")
        .skip(1)
        .take_while(|line| !line.starts_with('['));
    assert!(
        keep.any(|line| line == "deny.toml"),
        "deny.toml is absent from [keep]"
    );
}

#[test]
fn product_code_starts_processes_only_through_the_one_spawner() {
    let wrong = ratchet(Check::OneSpawner);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn product_code_waits_on_timers_only_at_allowlisted_sites() {
    let wrong = ratchet(Check::TimerAllowlist);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn product_code_reads_the_process_table_only_at_allowlisted_sites() {
    let wrong = ratchet(Check::ProcessTable);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn workspace_dependencies_follow_the_layer_policy() {
    let dir = top();
    let metadata = serde_json::from_slice(&cargo_metadata(&dir)).expect("Cargo metadata");
    let wrong = guard::check_layers(&dir, &metadata)
        .expect("layer check")
        .expect("measured layers");
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The process-table scan finds `ps`, `pgrep` and `pkill` named as a
/// program or by an absolute or relative path, a `/proc` path other than
/// this process's own and the kernel settings, libproc's process calls,
/// the procfs and sysinfo process lists and sysctl's process list, under
/// a `use` rename too; in code only, like the other scans, so a comment or a test
/// doesn't count, and a literal merely containing a name doesn't either.
#[test]
fn the_process_table_scan_finds_ps_pgrep_proc_and_sysctl() {
    let src = r##"
use libproc::processes::pids_by_type;
// Command::new("ps") in a comment
fn spawn() { Command::new("ps"); Command::new("/usr/bin/pgrep"); }
fn paths() { let p = ["/bin/ps", "/usr/bin/ps"]; }
fn kill() { Command::new("pkill"); }
fn crawl(pid: u32) { fs::read_dir("/proc"); fs::read(format!("/proc/{pid}/stat")); }
fn own() { fs::read_link("/proc/self/exe"); fs::read("/proc/sys/kernel/random/boot_id"); }
fn listed() { pids_by_type(ProcFilter::All); libproc::proc_pid::pidpath(1); }
fn mib() { let m = [CTL_KERN, KERN_PROC, KERN_PROC_ALL]; sysctlbyname("kern.proc.all"); }
fn not_one() { let _ = ("ups", "psql", "/procedures", "eps/ps x", "pgrep -f x"); }
fn relative() { Command::new("./ps"); Command::new("bin/pgrep"); }
use libproc::processes::pids_by_type as list_processes;
use libc::KERN_PROC as WHOLE_TABLE;
fn renamed() { list_processes(ProcFilter::All); let m = [CTL_KERN, WHOLE_TABLE]; }
fn crates() { procfs::process::all_processes(); let s = System::new_all(); s.refresh_processes(); }
use libc::KERN_PROCARGS2 as ONE_PROCESS;
fn args(pid: i32) { let m = [CTL_KERN, ONE_PROCESS, pid]; }
#[cfg(test)]
mod tests { fn t() { Command::new("ps"); } }
"##;
    let (code, _) = strip_tests(&mask(src));
    assert_eq!(
        file_sites_in(&code, src.as_bytes(), &PROCESS),
        [
            (4, "spawn"),
            (4, "spawn"),
            (5, "paths"),
            (5, "paths"),
            (6, "kill"),
            (7, "crawl"),
            (7, "crawl"),
            (9, "listed"),
            (9, "listed"),
            (10, "mib"),
            (10, "mib"),
            (12, "relative"),
            (12, "relative"),
            (15, "renamed"),
            (15, "renamed"),
            (16, "crates"),
            (16, "crates"),
            (16, "crates"),
            (16, "crates"),
            (18, "args"),
        ]
        .map(|(l, f)| (l, f.to_string()))
        .to_vec()
    );
    // Without the text as read, literals are blank: only code sites.
    assert_eq!(file_sites(&code, &PROCESS).len(), 10);
    // A kind with no literal sites reads the same either way.
    assert_eq!(
        file_sites_in(&code, src.as_bytes(), &SPAWN),
        file_sites(&code, &SPAWN)
    );
}

/// OUTDIR (2026-11-17): no product code compiles a build path into a
/// binary (`file!()`, `env!("OUT_DIR")`, `env!("CARGO_MANIFEST_DIR")`),
/// so no release that links an mdkg crate names the builder's folders.
/// The one site left is `mdkg version`'s `HERE`, a `const` bool
/// evaluated while compiling: the paths it compares never reach the
/// binary.
#[test]
fn product_code_compiles_in_no_build_path() {
    const CONST_ONLY: &[(&str, &str)] = &[(
        "crates/mdkg-cli/src/version.rs",
        "const HERE: bool = same(env!(\"MDKG_BUILD_ROOT\"), env!(\"CARGO_MANIFEST_DIR\"));",
    )];
    let mut wrong = Vec::new();
    for (file, list) in sites(&top(), &tests(), &BUILD_PATH).expect("the sources") {
        let text = fs::read_to_string(top().join(&file)).expect("the file");
        for (line, within) in list {
            let code = text.lines().nth(line - 1).unwrap_or_default().trim();
            if !CONST_ONLY.contains(&(file.as_str(), code)) {
                wrong.push(format!("{file}:{line} (in {within}): {code}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "build paths in product code:\n{}",
        wrong.join("\n")
    );
}

/// The build-path scan finds `file!()` (spaced, commented or renamed by a
/// `use` too) and the two variables as `env!`, `option_env!` and inside
/// `concat!`, in code only: not in a comment, a test item, another
/// literal or a `file != x` comparison.
#[test]
fn the_build_path_scan_finds_file_and_the_build_variables() {
    let src = r##"
// env!("OUT_DIR") in a comment
fn a() -> &'static str { env!("OUT_DIR") }
fn b() -> &'static str { concat!(env!("CARGO_MANIFEST_DIR"), "/x") }
fn c() -> Option<&'static str> { option_env!("OUT_DIR") }
fn d() -> &'static str { file!() }
fn not_one() { let _ = ("OUT_DIRS", "MY_OUT_DIR", "out_dir", "profile!()"); let _ = env!("MDKG_BUILD_UNIT"); }
fn spaced() -> &'static str { file /* where */ ! () }
fn renamed() -> &'static str { here![] }
fn not_called(file: u8) -> bool { file != 0 && !file_name() }
use std::file as here;
#[cfg(test)]
mod tests {
    fn t() { let _ = env!("CARGO_MANIFEST_DIR"); let _ = file!(); }
}
"##;
    let (code, _) = strip_tests(&mask(src));
    let found: Vec<Site> = file_sites_in(&code, src.as_bytes(), &BUILD_PATH);
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        found,
        at(&[
            (3, "a"),
            (4, "b"),
            (5, "c"),
            (6, "d"),
            (8, "spaced"),
            (9, "renamed")
        ])
    );
}

/// Not a check: the sites as the scan finds them, by file and function,
/// to write or lower an allowlist entry from.
#[test]
#[ignore = "prints the sites; run it with --run-ignored only --no-capture"]
fn print_sites() {
    for (label, kind) in [
        ("spawn", &SPAWN),
        ("raw-spawn", &RAW_SPAWN),
        ("timer", &TIMER),
        ("process", &PROCESS),
        ("build-path", &BUILD_PATH),
    ] {
        for (file, list) in sites(&top(), &tests(), kind).expect("the sources") {
            let mut by_fn: BTreeMap<String, usize> = BTreeMap::new();
            for (_, f) in list {
                *by_fn.entry(f).or_default() += 1;
            }
            let fns: Vec<String> = by_fn
                .iter()
                .map(|(f, n)| {
                    if f.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        format!("{f} = {n}")
                    } else {
                        format!("\"{f}\" = {n}")
                    }
                })
                .collect();
            println!("{label}\t{file}\t{{ {} }}", fns.join(", "));
        }
    }
}

/// The scan reads code only: comments, strings, char literals, `use`
/// items and test items don't count (a test-only field, variant or match
/// arm ends at its comma, and `all(test, ..)` is test-only), a lifetime
/// isn't a char literal, and a test module in its own file is named.
#[test]
fn the_scan_counts_product_code_only() {
    let src = r##"
use std::process::Command;
// Command::new("in a comment")
/* Command::new( /* nested */ Command::new( */
fn a<'a>(x: &'a str) -> char {
    let _ = "Command::new(";
    let _ = r#"Command::new(" { "#;
    let _ = '{';
    let _ = Command::new("git");
    '}'
}
#[cfg(test)]
#[allow(dead_code)]
mod tests {
    fn t() { let _ = std::process::Command::new("x"); { } }
}
#[cfg(test)]
mod more;
fn b() { std::thread::sleep(std::time::Duration::ZERO); }
struct Reader<'a> {
    #[cfg(test)]
    calls: HashMap<&'a str, usize>,
    #[cfg(test)]
    last: u8
}
impl<'a> Reader<'a> {
    fn run(&self) -> Result<(), E> { Command::new("git"); Ok(()) }
}
#[cfg(all(test, unix))]
fn fifo() { Command::new("mkfifo"); }
#[cfg(any(test, feature = "x"))]
fn shared() { Command::new("x"); }
#[cfg(not(test))]
fn real() { std::thread::sleep(D); }
enum E { #[cfg(test)] Fake(Vec<u8>), Real }
fn c(e: E) { match e { #[cfg(test)] E::Fake(_) => Command::new("f"), _ => x } }
"##;
    let (text, mods) = strip_tests(&mask(src));
    assert_eq!(mods, ["more"]);
    assert_eq!(text.len(), src.len());
    assert_eq!(
        String::from_utf8_lossy(&text).lines().count(),
        src.lines().count()
    );
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        file_sites(&text, &SPAWN),
        at(&[(9, "a"), (27, "run"), (32, "shared")])
    );
    assert_eq!(file_sites(&text, &TIMER), at(&[(19, "b"), (34, "real")]));
}

/// A site is a whole word, a call or a function value; a `use` that
/// renames the item or its module, or brings it in bare, makes its name
/// a site; a
/// definition, a longer name and a method of that name elsewhere aren't
/// sites; each site is counted in the innermost function around it.
#[test]
fn the_scan_follows_renames_and_function_values() {
    let src = r##"
use std::process::{Command as Process, Stdio};
use std::thread::sleep;
use tokio::time::{self, interval as tick};
use mdkg_store::git as raw;
fn spawn() { let _ = Process::new("git"); let _ = MyCommand::new(); }
fn runner() { raw::command(d); mdkg_git::common_command(c); my_git::command(d); }
fn outer() {
    fn inner() { sleep(D); }
    let f = std::thread::sleep;
    run(D, thread::sleep);
}
fn later() { let _ = tick(D); let _ = time::sleep_until(T); x.sleep(); }
fn sleep_for() {}
fn sleep(d: D) {}
"##;
    let text = strip_tests(&mask(src)).0;
    // A renamed timer module: `worker::sleep` and `clock::interval` are
    // sites, as `{self as ..}` is.
    let renamed = r##"
use std::thread as worker;
use tokio::time::{self as clock};
fn pass() { worker::sleep(D); }
fn tick() { let _ = clock::interval(D); other::sleep(D); }
"##;
    let at2 = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        file_sites(&strip_tests(&mask(renamed)).0, &TIMER),
        at2(&[(4, "pass"), (5, "tick")])
    );
    // A chain of renames: a renamed module stands for the module in the
    // file's other `use` items, so its item's rename is a site too.
    let chained = r##"
use std::process as proc;
use self::proc as p2;
use self::p2::Command as ChildCommand;
use mdkg_git as mg;
use mg::{self as mg2};
fn go() { ChildCommand::new("x").spawn(); }
fn git() { mg2::command(d); }
"##;
    // A rename names a module only at a path's head (or after `self`):
    // `crate::proc` and `other::mg` are other modules of the same name.
    let unrelated = r##"
use std::process as proc;
use crate::proc::Command as Task;
use mdkg_git as mg;
use other::mg::command as run;
fn go() { Task::new(); run(d); }
"##;
    assert_eq!(
        file_sites(&strip_tests(&mask(unrelated)).0, &RAW_SPAWN),
        at2(&[])
    );
    assert_eq!(
        file_sites(&strip_tests(&mask(unrelated)).0, &SPAWN),
        at2(&[])
    );
    assert_eq!(
        file_sites(&strip_tests(&mask(chained)).0, &RAW_SPAWN),
        at2(&[(7, "go")])
    );
    assert_eq!(
        file_sites(&strip_tests(&mask(chained)).0, &SPAWN),
        at2(&[(7, "go"), (8, "git")])
    );
    // Each `use` is read as a tree, so a rename counts in any shape:
    // a group's later member, nested groups, a leading `::`, `self` in a
    // group, a glob of the module, and a rename of a renamed item.
    let shapes = r##"
use std::process as proc;
use {std::fmt, proc::Command as Child};
use ::std::{io, process::{Stdio, Command as Nested}};
use proc::{self as p3};
use p3::Command as Third;
use self::Third as Fourth;
use std::thread::*;
use {std::time as clock, libproc::{self as lp}};
use lp::pidpath as where_is;
fn a() { Child::new("x"); }
fn b() { Nested::new("x"); }
fn c() { Fourth::new("x"); }
fn d() { sleep(D); clock::sleep(D); }
fn e() { where_is(1); }
fn f() { x.sleep(); }
"##;
    let shapes = strip_tests(&mask(shapes)).0;
    assert_eq!(
        file_sites(&shapes, &RAW_SPAWN),
        at2(&[(11, "a"), (12, "b"), (13, "c")])
    );
    assert_eq!(file_sites(&shapes, &TIMER), at2(&[(14, "d"), (14, "d")]));
    assert_eq!(file_sites(&shapes, &PROCESS), at2(&[(15, "e")]));
    // A group's member named after a rename is another module when the
    // group sits under a path (`crate::{proc::Command}`).
    let grouped_elsewhere = r##"
use std::process as proc;
use crate::{proc::Command as Task, other};
fn go() { Task::new(); }
"##;
    assert_eq!(
        file_sites(&strip_tests(&mask(grouped_elsewhere)).0, &RAW_SPAWN),
        at2(&[])
    );
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        file_sites(&text, &SPAWN),
        at(&[(6, "spawn"), (7, "runner"), (7, "runner")])
    );
    assert_eq!(
        file_sites(&text, &TIMER),
        at(&[
            (9, "inner"),
            (10, "outer"),
            (11, "outer"),
            (13, "later"),
            (13, "later")
        ])
    );
}

/// A source that asks its subscription for a timed look is a timer site
/// in its `look_within`; the trait's default, which asks for none, isn't,
/// and nor is a free function of that name.
#[test]
fn a_source_asking_for_a_timed_look_is_a_timer_site() {
    let src = r##"
trait Source {
    fn look_within(&self) -> Option<Duration> {
        None
    }
}
impl Source for Files {
    fn look_within(&self) -> Option<Duration> {
        (!self.done).then(poll_interval)
    }
}
impl Source for Pages {}
fn look_within(cap: Duration, every: Duration) -> Duration {
    cap.min(every)
}
"##;
    let text = strip_tests(&mask(src)).0;
    // The free function of the same name computes a duration and waits
    // for nothing: not a site.
    assert_eq!(
        file_sites(&text, &TIMER),
        vec![(8, "look_within".to_string())]
    );
    assert!(file_sites(&text, &SPAWN).is_empty());
}

/// A deadline made from the clock is a timer site (TIMERDEADLINE, review
/// #31): `Instant::now()` with a duration added, on one line or split
/// across lines, by `+` or `.checked_add(`, under a `use` rename too, and
/// a `let` binding of `Instant::now()` alone where the function binding it
/// adds a duration to it. A subtraction, a past instant, an elapsed time,
/// a field of that name, another function's binding, and the form in a
/// comment, a string or test code aren't deadlines.
#[test]
fn the_timer_scan_sees_deadlines() {
    let src = r##"
use std::time::{Duration, Instant as Clock};
fn one(d: Duration) { let until = std::time::Instant::now() + d; }
fn split(d: Duration) {
    let until = Instant::now()
        + d;
    let late = Instant::now() /* why */ .checked_add(d);
}
fn renamed(d: Duration) { wait(Clock::now() + d); }
fn bound(d: Duration) {
    let now = Instant::now();
    let until = now + d;
    let cap = now
        .checked_add(d);
    let took = now.elapsed();
    let field = self.now + d;
}
fn other(start: Instant, d: Duration) {
    let took = Instant::now() - start;
    let past = Instant::now().checked_sub(d);
    let theirs = now + d;
    // Instant::now() + d
    let s = "Instant::now() + d";
}
#[cfg(test)]
fn fake(d: Duration) { let until = Instant::now() + d; }
fn tokens(d: Duration) {
    let a = Instant
        ::now() + d;
    let b = std :: time :: Instant :: now ( ) + d;
    let now = std::time::Instant
        ::now();
    let c = now + d;
}
fn shadows(d: Duration) {
    let now = Instant::now();
    fn inner(now: Duration, d: Duration) -> Duration { now + d }
    let f = |now: Duration| now + d;
    let g = move |(a, now): (u8, Duration)| { now + d };
    let h = |x: u8| now + d;
}
fn reassigned(d: Duration, e: Duration) {
    let mut now = Instant::now();
    now += d;
    let late = now + e;
}
fn rebound(d: Duration) {
    let mut now = Instant::now();
    now = later();
    let a = now + d;
    let now = Instant::now() - d;
    let b = now + d;
}
"##;
    let text = strip_tests(&mask(src)).0;
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        file_sites(&text, &TIMER),
        at(&[
            (3, "one"),
            (5, "split"),
            (7, "split"),
            (9, "renamed"),
            (12, "bound"),
            (13, "bound"),
            // Split between tokens: `Instant\n::now()`, `Instant :: now ( )`.
            (28, "tokens"),
            (30, "tokens"),
            (33, "tokens"),
            // A nested function's or a closure's own `now` isn't the
            // binding; a closure that doesn't rebind it sees it.
            (40, "shadows"),
            // `now += d` makes the deadline; `now + e` after it adds to an
            // earlier deadline, not to the clock's now.
            (44, "reassigned"),
        ])
    );
    // Only the timer kind finds deadlines.
    assert!(file_sites(&text, &SPAWN).is_empty());
}

/// A tokio timeout is a timer site (TIMERTOKIO): `time::timeout` and
/// `time::timeout_at` by path, as a call or a function value, and the
/// names a `use` gives them, bare, renamed or through a renamed module.
/// A method or another type's item of that name, a longer name, a
/// definition, a bare `timeout` in a file that doesn't import it, and the
/// form in a comment, a string or test code aren't sites.
#[test]
fn the_timer_scan_sees_tokio_timeouts() {
    let src = r##"
use tokio::time::{self as clock, timeout, timeout_at as until};
async fn path(d: Duration, f: F) { tokio::time::timeout(d, f).await; }
async fn at(t: Instant, f: F) { let _ = tokio::time::timeout_at(t, f).await; }
fn value(fs: Vec<F>) { fs.into_iter().map(|f| time::timeout(D, f)); }
async fn bare(d: Duration, f: F) { timeout(d, f).await; }
async fn renamed(t: Instant, f: F) { until(t, f).await; }
async fn module(d: Duration, f: F) { clock::timeout(d, f).await; clock::timeout_at(T, f).await; }
fn not_sites(c: Config, s: Socket) {
    s.timeout(D);
    let _ = Config::timeout(&c);
    let _ = c.timeout;
    let _ = time::timeout_ms(D);
    let _ = other::timeout_at(T);
    // tokio::time::timeout(d, f)
    let s = "time::timeout(d, f)";
}
fn timeout() {}
#[cfg(test)]
async fn fake(d: Duration, f: F) { tokio::time::timeout(d, f).await; }
"##;
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    assert_eq!(
        file_sites(&strip_tests(&mask(src)).0, &TIMER),
        at(&[
            (3, "path"),
            (4, "at"),
            (5, "value"),
            (6, "bare"),
            (7, "renamed"),
            (8, "module"),
            (8, "module"),
        ])
    );
    // A function that binds the imported name itself (a parameter, a
    // `let`, a closure parameter, a match-arm or `for` pattern) means its
    // own value by it, and a binding or field-name position is never a
    // site (F1); a function value in a field's init is (F2).
    let bound = r##"
use tokio::time::timeout;
fn duration(timeout: Duration) -> Duration { timeout }
fn local() { let timeout = D; wait(timeout); }
fn closure() { let f = |timeout: Duration| timeout * 2; }
fn arm(o: Option<D>) { match o { Some(timeout) => wait(timeout), None => {} } }
fn looped(v: Vec<D>) { for timeout in v { wait(timeout); } }
struct Config { timeout: Duration }
fn build(d: Duration) -> Config { Config { timeout: d } }
async fn real(f: F) { timeout(D, f).await; }
fn callbacks() -> Callbacks { Callbacks { run: timeout } }
fn blocks(o: Option<u8>) { match o { Some(x) => { x; } None => { timeout(D, F); } } }
impl Bound for Job { fn run(&self) { timeout(D, F); } }
"##;
    assert_eq!(
        file_sites(&strip_tests(&mask(bound)).0, &TIMER),
        at(&[(10, "real"), (11, "callbacks"), (12, "blocks"), (13, "run")])
    );
    // Without the import, a bare `timeout` names something else.
    let unimported = r##"
use std::time::Duration;
fn bare(d: Duration) { timeout(d); timeout_at(d); }
"##;
    assert_eq!(
        file_sites(&strip_tests(&mask(unimported)).0, &TIMER),
        at(&[])
    );
    assert!(file_sites(&strip_tests(&mask(src)).0, &SPAWN).is_empty());
}

/// A site moved to another function of the same file fails, though the
/// file's count is unchanged: a site is known by its function.
#[test]
fn a_site_swapped_into_another_function_fails() {
    let file = "crates/x/src/a.rs".to_string();
    let allowed = BTreeMap::from([(
        file.clone(),
        BTreeMap::from([("run".to_string(), 1), ("probe".to_string(), 1)]),
    )]);
    let found = |fns: &[&str]| {
        BTreeMap::from([(
            file.clone(),
            fns.iter()
                .enumerate()
                .map(|(k, f)| (k + 1, (*f).to_string()))
                .collect::<Vec<Site>>(),
        )])
    };
    let compare = |found: &BTreeMap<String, Vec<Site>>| -> Vec<String> {
        compare("l", found, &allowed)
            .into_iter()
            .map(|v| v.message)
            .collect()
    };
    assert!(compare(&found(&["probe", "run"])).is_empty());
    let wrong = compare(&found(&["run", "launch"]));
    assert_eq!(wrong.len(), 2, "{wrong:?}");
    assert!(wrong[0].contains("launch has 1 site(s)"), "{wrong:?}");
    assert!(wrong[1].contains("probe has no sites left"), "{wrong:?}");
    let wrong = compare(&found(&["run", "run", "probe"]));
    assert!(wrong[0].contains("more than the 1"), "{wrong:?}");
    let wrong = compare(&BTreeMap::new());
    assert!(wrong[0].contains("remove its entry"), "{wrong:?}");
}

// The kernel's guards (one kernel, many interfaces, 2026-11-12): each
// list below starts at today's code and only shrinks, to empty once the
// last family moves into the library.

/// Whether a product file is MCP's or `serve`'s code.
fn interface_file(rel: &str) -> bool {
    rel == "crates/mdkg-api/src/mcp.rs"
        || rel.starts_with("crates/mdkg-api/src/mcp/")
        || rel == "crates/mdkg-cli/src/mcp.rs"
        || rel == "crates/mdkg-cli/src/serve_cli.rs"
        || rel.starts_with("crates/mdkg-cli/src/serve_cli/")
        || rel == "crates/mdkg-cli/src/ops_exec.rs"
        || rel == "crates/mdkg-cli/src/ops_exec/served.rs"
        || rel.starts_with("crates/mdkg-serve/src/")
}

/// Starts in MCP or `serve` of another program, by file and function,
/// with the program.
const OTHER_PROGRAMS: &[(&str, &str, &str)] = &[
    ("crates/mdkg-cli/src/serve_cli/git_hook.rs", "git", "git"),
    (
        "crates/mdkg-cli/src/serve_cli/git_serve.rs",
        "connect",
        "git",
    ),
];

/// What's wrong with the process starts `found` in MCP and `serve`: a
/// start `OTHER_PROGRAMS` doesn't name (a start of this program, which
/// serve's subprocess backend made until it went in 0.7.5, or another
/// program's not listed), and a listed one that's gone.
fn interface_starts(found: &BTreeMap<String, Vec<Site>>) -> Vec<String> {
    let known: Vec<(&str, &str)> = OTHER_PROGRAMS.iter().map(|(f, n, _)| (*f, *n)).collect();
    let mut wrong = Vec::new();
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for (file, list) in found.iter().filter(|(f, _)| interface_file(f)) {
        for (line, f) in list {
            match known.iter().find(|(kf, kn)| kf == file && kn == f) {
                Some(k) => seen.push(*k),
                None => wrong.push(format!(
                    "{file}:{line} ({f}) starts a process in MCP or serve code: run an \
                     operation through the library (`Call::run`), not this program; another \
                     program goes on OTHER_PROGRAMS with what it runs"
                )),
            }
        }
    }
    for (file, f) in known {
        if !seen.contains(&(file, f)) {
            wrong.push(format!(
                "{file}: {f} starts no process now: take it off its list (the lists only \
                 shrink)"
            ));
        }
    }
    wrong
}

/// R4: MCP and `serve` never start this program (and start another only
/// where `OTHER_PROGRAMS` says).
#[test]
fn mcp_and_serve_never_start_this_program() {
    let wrong = interface_starts(&sites(&top(), &tests(), &SPAWN).expect("the sources"));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// R4: the count of CLI modules holding op logic (a call into the store,
/// graph or coordinator crates) only shrinks: `cli-op-modules.txt` names
/// them, one a line.
#[test]
fn the_cli_modules_holding_op_logic_only_shrink() {
    let wrong = ratchet(Check::CliOpModules);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The files that deny dead and unused code at their top: the library,
/// and each interface's dispatcher.
const DENY_DEAD_CODE: &[&str] = &[
    "crates/mdkg-api/src/lib.rs",
    "crates/mdkg-cli/src/dispatch.rs",
];

/// Whether a file's code denies dead and unused code for the whole file
/// (`#![deny(dead_code, unused)]`), and allows neither back anywhere.
fn denies_dead_code(text: &str) -> bool {
    let code = String::from_utf8(mask(text)).expect("utf8");
    let flat: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let denied = flat.split("#![deny(").skip(1).any(|rest| {
        let list = rest.split(')').next().unwrap_or_default();
        let lints: Vec<&str> = list.split(',').collect();
        lints.contains(&"dead_code") && lints.contains(&"unused")
    });
    let allowed = ["allow(", "expect("].iter().any(|attr| {
        flat.split(attr).skip(1).any(|rest| {
            let list = rest.split(')').next().unwrap_or_default();
            list.split(',')
                .any(|l| l == "dead_code" || l == "unused" || l.starts_with("unused_"))
        })
    });
    denied && !allowed
}

/// R4: the library and the dispatchers deny dead and unused code.
#[test]
fn the_library_and_the_dispatchers_deny_dead_code() {
    for rel in DENY_DEAD_CODE {
        let text = fs::read_to_string(top().join(rel)).expect("a listed file");
        assert!(
            denies_dead_code(&text),
            "{rel} must start with `#![deny(dead_code, unused)]` and allow neither back"
        );
    }
}

/// Each guard fails on a planted violation.
#[test]
fn the_kernel_guards_fail_on_planted_violations() {
    // Every listed start, whatever the list holds.
    let mut today: BTreeMap<String, Vec<Site>> = BTreeMap::new();
    let listed = OTHER_PROGRAMS.iter().map(|(f, n, _)| (*f, *n));
    for (line, (file, f)) in listed.enumerate() {
        today
            .entry(file.into())
            .or_default()
            .push((line + 1, f.into()));
    }
    assert_eq!(interface_starts(&today), Vec::<String>::new());
    // A new start in MCP, in serve's crate, or in the operations' shared
    // module; a start outside MCP and serve is the spawn ratchet's.
    for (file, f) in [
        ("crates/mdkg-api/src/mcp.rs", "call_tool"),
        ("crates/mdkg-cli/src/mcp.rs", "serve"),
        ("crates/mdkg-serve/src/router.rs", "route"),
        ("crates/mdkg-cli/src/ops_exec.rs", "map_args"),
        ("crates/mdkg-cli/src/ops_exec/served.rs", "apply"),
    ] {
        let mut planted = today.clone();
        planted.entry(file.into()).or_default().push((9, f.into()));
        assert_eq!(interface_starts(&planted).len(), 1, "{file} {f}");
    }
    let mut elsewhere = today.clone();
    elsewhere.insert("crates/mdkg-cli/src/run.rs".into(), vec![(1, "x".into())]);
    assert!(interface_starts(&elsewhere).is_empty());
    // A start that went away must come off its list.
    let mut gone = today.clone();
    let (file, f, _) = OTHER_PROGRAMS[0];
    gone.get_mut(file)
        .expect("a listed start's file")
        .retain(|(_, name)| name != f);
    assert_eq!(interface_starts(&gone).len(), 1);

    // A CLI module that starts calling the store, and one listed that
    // no longer does; a comment or a string doesn't count, a `use` does.
    let file = |rel: &str, src: &str| (rel.to_string(), mask(src));
    let product: BTreeMap<String, Vec<u8>> = [
        file("crates/mdkg-cli/src/a.rs", "use mdkg_graph::Index;"),
        file(
            "crates/mdkg-cli/src/b.rs",
            "fn b() { mdkg_coord_sqlite::Store::open(p); }",
        ),
        file(
            "crates/mdkg-cli/src/c.rs",
            "// mdkg_log\nfn c() { \"mdkg_index\"; }",
        ),
        file(
            "crates/mdkg-cli/src/d.rs",
            "fn d() { my_mdkg_graph(); mdkg_graphs(); }",
        ),
        file("crates/mdkg-api/src/e.rs", "use mdkg_graph::Index;"),
    ]
    .into_iter()
    .collect();
    let found = op_logic_modules(&product);
    assert_eq!(
        found,
        [
            ("crates/mdkg-cli/src/a.rs".to_string(), 1),
            ("crates/mdkg-cli/src/b.rs".to_string(), 1)
        ]
    );
    let thin_cli =
        |found: &[(String, usize)], listed: &[&str]| thin_cli("cli-op-modules.txt", found, listed);
    assert!(
        thin_cli(
            &found,
            &["crates/mdkg-cli/src/a.rs", "crates/mdkg-cli/src/b.rs"]
        )
        .is_empty()
    );
    let unlisted = thin_cli(&found, &["crates/mdkg-cli/src/a.rs"]);
    assert_eq!(unlisted.len(), 1);
    assert_eq!(
        unlisted[0].path.as_deref(),
        Some("crates/mdkg-cli/src/b.rs")
    );
    assert_eq!(unlisted[0].line, Some(1), "{unlisted:?}");
    let later = BTreeMap::from([file(
        "crates/mdkg-cli/src/f.rs",
        "// mdkg_graph\nfn f() {}\n\nfn g() { mdkg_log::x(); mdkg_graph::y(); }",
    )]);
    assert_eq!(
        op_logic_modules(&later),
        [("crates/mdkg-cli/src/f.rs".to_string(), 4)]
    );
    assert_eq!(
        thin_cli(
            &found,
            &[
                "crates/mdkg-cli/src/a.rs",
                "crates/mdkg-cli/src/b.rs",
                "crates/mdkg-cli/src/c.rs"
            ]
        )
        .len(),
        1
    );

    // The deny attribute: missing, partial, allowed back, or only in a
    // comment fails; either order passes.
    assert!(denies_dead_code(
        "//! x\n#![deny(dead_code, unused)]\nfn a() {}"
    ));
    assert!(denies_dead_code(
        "#![deny(\n    unused,\n    dead_code,\n)]"
    ));
    assert!(!denies_dead_code("fn a() {}"));
    assert!(!denies_dead_code("#![deny(dead_code)]"));
    assert!(!denies_dead_code("// #![deny(dead_code, unused)]"));
    assert!(!denies_dead_code(
        "#![deny(dead_code, unused)]\n#[allow(dead_code)]\nfn a() {}"
    ));
    assert!(!denies_dead_code(
        "#![deny(dead_code, unused)]\n#[expect(clippy::x)]\n#[allow(unused_imports)]\nuse a;"
    ));
    assert!(!denies_dead_code(
        "#![deny(dead_code, unused)]\n#[expect(dead_code)]\nfn a() {}"
    ));
    assert!(denies_dead_code(
        "#![deny(dead_code, unused)]\n#[expect(clippy::x)]\nfn a() {}"
    ));
}

struct FixtureCleanup<'a>(&'a common::temp::Root);

impl Drop for FixtureCleanup<'_> {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

/// A repository with guard.toml, the four baselines, and one product file:
/// one allowed spawn site, an empty timer list and op-module list, and
/// one git-spawn budget.
fn guarded() -> common::temp::Root {
    let dir = common::temp::dir("mdkg-guard");
    // Anchor guard's repository discovery even when TMPDIR is in a checkout.
    common::test_git::init(&dir, "baseline");
    fs::create_dir_all(dir.join("guard")).expect("baselines");
    fs::create_dir_all(dir.join("crates/x/src")).expect("sources");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\", \"timer-allowlist\", \
         \"cli-op-modules\", \"git-spawn-budgets\"]\n",
    )
    .expect("guard.toml");
    fs::write(
        dir.join("guard/spawn-allowlist.toml"),
        "[[site]]\nfile = \"crates/x/src/a.rs\"\nfunctions = { run = 1 }\nreason = \"r\"\npermanent = \"fixture\"\n",
    )
    .expect("spawn list");
    fs::write(dir.join("guard/timer-allowlist.toml"), "# empty\n").expect("timer list");
    fs::write(dir.join("guard/cli-op-modules.txt"), "# none\n").expect("module list");
    fs::write(
        dir.join("guard/git-spawn-budgets.toml"),
        "[[budget]]\ncommand = \"list\"\nceiling = 0\nreason = \"r\"\npermanent = \"fixture\"\n",
    )
    .expect("budgets");
    fs::write(
        dir.join("crates/x/src/a.rs"),
        "use std::process::Command;\nfn run() { Command::new(\"a\"); }\n",
    )
    .expect("a.rs");
    dir
}

/// The process-table check through the guard and `mdkg guard`: a `pgrep`
/// planted outside the baseline fails at its file and line, and an entry
/// no code needs any more fails too, so the baseline only shrinks.
#[test]
fn a_planted_process_crawl_fails_mdkg_guard() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"process-table\"]\n",
    )
    .expect("guard.toml");
    fs::write(dir.join("guard/process-table.toml"), "# empty\n").expect("list");
    let crawl = |dir: &Path| guard::check(dir, Check::ProcessTable, None).expect("a check");
    assert_eq!(crawl(&dir), Some(vec![]));
    assert_eq!(guard_cmd(&dir, &[]).0, 0);

    fs::write(
        dir.join("crates/x/src/b.rs"),
        "use std::process::Command;\n\nfn look() { Command::new(\"pgrep\"); }\n",
    )
    .expect("planted");
    let wrong = crawl(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/b.rs"));
    assert_eq!(wrong[0].line, Some(3));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");
    let found = &v["data"]["checks"][0];
    assert_eq!(found["name"], "process-table", "{v}");
    assert_eq!(found["violations"][0]["rule"], "process-table.toml", "{v}");
    assert_eq!(found["violations"][0]["path"], "crates/x/src/b.rs", "{v}");
    assert_eq!(found["violations"][0]["line"], 3, "{v}");

    // Listed, it passes; removed from the code, its entry fails.
    fs::write(
        dir.join("guard/process-table.toml"),
        "[[site]]\nfile = \"crates/x/src/b.rs\"\nfunctions = { look = 1 }\nreason = \"r\"\npermanent = \"fixture\"\n",
    )
    .expect("list");
    assert_eq!(crawl(&dir), Some(vec![]));
    fs::write(dir.join("crates/x/src/b.rs"), "fn look() {}\n").expect("removed");
    let stale = crawl(&dir).expect("violations");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].path.as_deref(), Some("crates/x/src/b.rs"));
    assert_eq!(guard_cmd(&dir, &[]).0, 2);
}

/// A deadline planted in product code fails the timer check, and `mdkg
/// guard`, at its file and line until timer-allowlist.toml has its row;
/// with the row it passes (TIMERDEADLINE, review #31).
#[test]
fn a_planted_deadline_fails_mdkg_guard_until_its_row() {
    let dir = guarded();
    let timers = |dir: &Path| guard::check(dir, Check::TimerAllowlist, None).expect("a check");
    assert_eq!(timers(&dir), Some(vec![]));
    fs::write(
        dir.join("crates/x/src/wait.rs"),
        "use std::time::{Duration, Instant};\n\nfn wait(d: Duration) -> Instant {\n    \
         Instant\n        ::now()\n        + d\n}\n",
    )
    .expect("planted");
    let wrong = timers(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/wait.rs"));
    assert_eq!(wrong[0].line, Some(4));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");

    fs::write(
        dir.join("guard/timer-allowlist.toml"),
        format!(
            "[[site]]\nfile = \"crates/x/src/wait.rs\"\nfunctions = {{ wait = 1 }}\n\
             reason = \"a planted deadline\"\nowner = {TEST_OWNER:?}\nexpires = 2099-12-31\n"
        ),
    )
    .expect("timer list");
    assert_eq!(timers(&dir), Some(vec![]));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{v}");
    fs::remove_dir_all(dir).unwrap();
}

/// A tokio timeout planted in product code, by path and through a `use`,
/// fails the timer check, and `mdkg guard`, at its file and line until
/// timer-allowlist.toml has its row; with the row it passes (TIMERTOKIO).
#[test]
fn a_planted_tokio_timeout_fails_mdkg_guard_until_its_row() {
    let dir = guarded();
    let timers = |dir: &Path| guard::check(dir, Check::TimerAllowlist, None).expect("a check");
    assert_eq!(timers(&dir), Some(vec![]));
    fs::write(
        dir.join("crates/x/src/bound.rs"),
        "use tokio::time::{self, timeout_at};\n\nasync fn bound(d: Duration, f: F) {\n    \
         let _ = time::timeout(d, f).await;\n}\n\nasync fn until(t: Instant, f: F) {\n    \
         let _ = timeout_at(t, f).await;\n}\n",
    )
    .expect("planted");
    // One violation for the file, at its first site, naming both.
    let wrong = timers(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/bound.rs"));
    assert_eq!(wrong[0].line, Some(4));
    assert!(
        wrong[0].message.contains(r#"[(4, "bound"), (8, "until")]"#),
        "{wrong:?}"
    );
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");

    fs::write(
        dir.join("guard/timer-allowlist.toml"),
        format!(
            "[[site]]\nfile = \"crates/x/src/bound.rs\"\nfunctions = {{ bound = 1, until = 1 }}\n\
             reason = \"a planted tokio timeout\"\nowner = {TEST_OWNER:?}\nexpires = 2099-12-31\n"
        ),
    )
    .expect("timer list");
    assert_eq!(timers(&dir), Some(vec![]));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{v}");
    fs::remove_dir_all(dir).unwrap();
}

/// The one-spawner check through the guard and `mdkg guard`: a raw
/// process start in a spawner file passes, one outside it fails at its
/// file and line (a call through a runner isn't one), a baseline entry for
/// a spawner file or for a site that went fails, and enabling the check
/// with no `spawner` files refuses guard.toml.
#[test]
fn a_raw_spawn_outside_the_spawner_fails_mdkg_guard() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    let config = "baselines = \"guard\"\nchecks = [\"one-spawner\"]\n";
    fs::write(dir.join("guard.toml"), config).expect("guard.toml");
    fs::write(dir.join("guard/one-spawner.toml"), "# empty\n").expect("list");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{v}");
    assert!(v.to_string().contains("spawner"), "{v}");

    fs::write(
        dir.join("guard.toml"),
        format!("{config}spawner = [\"crates/x/src/a.rs\"]\n"),
    )
    .expect("guard.toml");
    let raw = |dir: &Path| guard::check(dir, Check::OneSpawner, None).expect("a check");
    assert_eq!(raw(&dir), Some(vec![]));
    assert_eq!(guard_cmd(&dir, &[]).0, 0);

    fs::write(
        dir.join("crates/x/src/b.rs"),
        "use tokio::process::Command as Proc;\n\nfn go() { git::command(d); Proc::new(\"x\"); }\n",
    )
    .expect("planted");
    let wrong = raw(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/b.rs"));
    assert_eq!(wrong[0].line, Some(3));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");
    let found = &v["data"]["checks"][0];
    assert_eq!(found["name"], "one-spawner", "{v}");
    assert_eq!(found["violations"][0]["rule"], "one-spawner.toml", "{v}");

    // Listed, it passes; an entry for the spawner itself, or for a site
    // that went, fails.
    let entry = |file: &str, f: &str| {
        format!(
            "[[site]]\nfile = \"{file}\"\nfunctions = {{ {f} = 1 }}\nreason = \"r\"\npermanent = \"fixture\"\n"
        )
    };
    fs::write(
        dir.join("guard/one-spawner.toml"),
        entry("crates/x/src/b.rs", "go"),
    )
    .expect("list");
    assert_eq!(raw(&dir), Some(vec![]));
    fs::write(
        dir.join("guard/one-spawner.toml"),
        entry("crates/x/src/b.rs", "go") + "\n" + &entry("crates/x/src/a.rs", "run"),
    )
    .expect("list");
    let spawner = raw(&dir).expect("violations");
    assert_eq!(spawner.len(), 1, "{spawner:?}");
    assert_eq!(spawner[0].path.as_deref(), Some("crates/x/src/a.rs"));
    fs::write(
        dir.join("guard/one-spawner.toml"),
        entry("crates/x/src/b.rs", "go"),
    )
    .expect("list");
    fs::write(dir.join("crates/x/src/b.rs"), "fn go() {}\n").expect("removed");
    let stale = raw(&dir).expect("violations");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].path.as_deref(), Some("crates/x/src/b.rs"));
}

/// Both spawn scans find an exec (KEXECSCAN): every libc, nix and rustix
/// exec call of the table by path (space and comments around its `::`,
/// rustix's versioned runtime module) and through a `use` (bare, renamed,
/// `self::`, a renamed module, a glob), and std's `CommandExt::exec` as a
/// method or a path in a file with the trait in scope (a `use`, `as _`, a
/// rename, a unix prelude or process glob, a full path). Every reference
/// to an imported name counts, through any path. Not a longer name, a
/// field or method after `.`, a definition, another type's `exec` in a
/// file without the trait, or test code.
#[test]
fn the_spawn_scans_find_exec_calls() {
    let at = |v: &[(usize, &str)]| -> Vec<Site> {
        v.iter().map(|(l, f)| (*l, (*f).to_string())).collect()
    };
    let both = |src: &str| {
        let text = strip_tests(&mask(src)).0;
        let spawn = file_sites(&text, &SPAWN);
        assert_eq!(spawn, file_sites(&text, &RAW_SPAWN), "{src}");
        assert_eq!(file_sites(&text, &TIMER), at(&[]), "{src}");
        spawn
    };
    let calls = r##"
use libc::execve;
use libc::execvp as run_program;
use nix::unistd as u;
use rustix::runtime::execveat;
fn a() { libc::execv(p, v); ::libc::execle(p, a); libc::fexecve(f, v, e); libc::execveat(d, p, a, e, f); }
fn b() { execve(p, v, e); run_program(p, v); self::execve(p, v, e); }
fn c() { nix::unistd::execvp(p, a); u::execv(p, a); u::fexecve(f, a, e); nix::unistd::execve(p, a, e); u::execvpe(p, a, e); unistd::execveat(d, p, a, e, f); }
fn d() { rustix::runtime::execve(p, a, e); execveat(d, p, a, e, f); rustix::runtime_448b8ad740e2a26f::execveat(d, p, a, e, f); }
fn e() { let f = libc::execvpe; run(libc::execlp); libc::execvP(p, a); libc::exect(p, a, e); libc::execlpe(p, a); libc::execl(p, a); }
fn spaced() { libc :: execv(p, v); u::
    execv(p, a); nix::unistd:: /* why */ execve(p, a, e); }
fn not_one() { my_execv(); libc::execvx(); x.execve; fn execve() {} }
// libc::execv(p, v) in a comment
fn s() { let _ = "libc::execve"; }
#[cfg(test)]
fn t() { libc::execv(p, v); }
"##;
    let calls = both(calls);
    let lines: Vec<usize> = calls.iter().map(|(l, _)| *l).collect();
    assert_eq!(
        lines,
        [
            6, 6, 6, 6, 7, 7, 7, 8, 8, 8, 8, 8, 8, 9, 9, 9, 10, 10, 10, 10, 10, 10, 11, 12, 12
        ],
        "{calls:?}"
    );
    assert_eq!(
        calls[22..],
        at(&[(11, "spaced"), (12, "spaced"), (12, "spaced")])
    );
    for src in [
        "\nuse libc::*;\nfn go() { execvP(p, a); }\n",
        // Any path to a table name is an exec (F9's probed forms).
        "\n\nfn go() { crate::sys::execve(p, a, e); }\n",
        "\n\nfn go() { sys::execv(p, a); }\n",
        "\nuse crate::sys::execve;\nfn go() { execve(p, a, e); }\n",
        "\nuse crate::sys::*;\nfn go() { execvp(p, a); }\n",
        "\nextern crate libc as c;\nfn go() { c::execv(p, a); }\n",
        "\nuse crate::sys::execvp as run;\nfn go() { run(p, a); }\n",
        "\nuse nix::unistd::*;\nfn go() { execvpe(p, a, e); }\n",
        "\nuse rustix::runtime_448b8ad740e2a26f as rt;\nfn go() { rt::execve(p, a, e); }\n",
        "\nuse rustix::runtime_448b8ad740e2a26f::execveat as at;\nfn go() { at(d, p, a, e, f); }\n",
        "\nuse nix as n;\nfn go() { n::unistd::execv(p, a); }\n",
        "\nuse libc::execv;\nfn go() { self ::\n execv(p, a); }\n",
    ] {
        let line = src.lines().count();
        assert_eq!(both(src), at(&[(line, "go")]), "{src}");
    }
    // Every reference to an imported exec counts, a binding of its name
    // and the binding's own position included (a parameter's sits in the
    // signature, outside the body: `(top)`), which fails closed; an arm
    // whose body is a block with no trailing comma hides nothing either.
    // One alias bound to two modules in sibling scopes names both.
    let unhidden = r##"
use libc::execve;
fn param(execve: u8) { execve; }
fn after() { let execve = 1; execve; }
fn nested() { { let execve = 1; execve; } execve(p, v, e); }
fn closure() { let g = |execve: u8| execve; }
fn arm(x: O) { let y = 1; match x { Some(execve) => execve, None => 0 }; execve(p, v, e); }
fn shadow_self() { let execve = 1; self::execve(p, v, e); }
fn init() { let execve = execve(p, v, e); }
fn a() { use libc as sys; sys::execl(p, a); }
fn b() { use nix::unistd as sys; sys::execv(p, a); }
fn unsafe_arm(x: O) { match x { Some(_) => unsafe { execve(p, v, e) } None => 0 } }
"##;
    assert_eq!(
        both(unhidden),
        at(&[
            (3, "(top)"),
            (3, "param"),
            (4, "after"),
            (4, "after"),
            (5, "nested"),
            (5, "nested"),
            (5, "nested"),
            (6, "closure"),
            (6, "closure"),
            (7, "arm"),
            (7, "arm"),
            (7, "arm"),
            (8, "shadow_self"),
            (8, "shadow_self"),
            (9, "init"),
            (9, "init"),
            (10, "a"),
            (11, "b"),
            (12, "unsafe_arm"),
        ])
    );
    // A macro's `$crate::` path, outside any function.
    let in_macro = "\n\nmacro_rules! go { () => { $crate::sys::execv(p, a) }; }\n";
    assert_eq!(both(in_macro), at(&[(3, "(top)")]));
    let with_trait = r##"
use std::os::unix::process::CommandExt;
use std::process::Command;
fn go(mut c: Command) -> io::Error { c.exec() }
fn chained() -> io::Error { Command::new("x")
    .arg("y")
    .exec() }
fn ufcs(c: &mut Command) { CommandExt::exec(c); let f = <Command as CommandExt>::exec; }
fn not_one(s: &S) { let _ = s.exec; let exec = 1; s.execute(); }
impl S { fn exec(&self) {} }
#[cfg(test)]
fn t(c: &mut Command) { c.exec(); }
"##;
    assert_eq!(
        both(with_trait),
        at(&[
            (4, "go"),
            (5, "chained"),
            (7, "chained"),
            (8, "ufcs"),
            (8, "ufcs")
        ])
    );
    for src in [
        "\nuse std::os::unix::process::CommandExt as _;\nfn go(c: &mut Command) { c.exec(); }\n",
        "\nuse std::os::unix::process::CommandExt as Ext;\nfn go(c: &mut Command) { Ext::exec(c); }\n",
        "\nuse std::os::unix::prelude::*;\nfn go(c: &mut Command) { c.exec(); }\n",
        "\nuse std::os::unix::process as up;\nuse up::*;\nfn go(c: &mut Command) { c.exec(); }\n",
        "\n\nfn go(c: &mut Command) { std::os::unix::process::CommandExt::exec(c); }\n",
        "\nuse std::os::unix::{process::{CommandExt as _}, fs};\nfn go(c: &mut Command) { c\n.exec(); }\n",
    ] {
        let line = src.lines().count();
        assert_eq!(both(src), at(&[(line, "go")]), "{src}");
    }
    // Another type's `exec`, in a file without the trait: not a site.
    let without_trait = r##"
use std::process::Stdio;
struct Step;
impl Step { fn exec(&self, n: &str) {} }
fn go(s: &Step) { s.exec("copy"); Step::exec(s, "x"); }
// use std::os::unix::process::CommandExt; c.exec()
fn s() { let _ = "CommandExt"; }
#[cfg(test)]
mod tests { use std::os::unix::process::CommandExt; }
"##;
    assert_eq!(both(without_trait), at(&[]));
}

/// The spawn-allowlist and one-spawner checks through the guard: an
/// exec planted outside both lists fails each check at its file and line,
/// and listed, it passes.
#[test]
fn a_planted_exec_fails_the_spawn_checks() {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\", \"one-spawner\"]\n\
         spawner = [\"crates/x/src/a.rs\"]\n",
    )
    .expect("guard.toml");
    fs::write(dir.join("guard/one-spawner.toml"), "# empty\n").expect("list");
    let check = |dir: &Path, which| guard::check(dir, which, None).expect("a check");
    assert_eq!(check(&dir, Check::SpawnAllowlist), Some(vec![]));
    assert_eq!(check(&dir, Check::OneSpawner), Some(vec![]));
    for (planted, line) in [
        (
            "use std::os::unix::process::CommandExt as _;\n\nfn go(c: &mut Command) { c.exec(); }\n",
            3,
        ),
        ("\nfn go() { unsafe { libc::execvp(p, a) }; }\n", 2),
        (
            "use nix::unistd::execv as run;\nfn go() { run(p, a); }\n",
            2,
        ),
        ("\n\n\nfn go() { rustix::runtime::execve(p, a, e); }\n", 4),
        (
            "fn go() {\n    rustix::runtime_448b8ad740e2a26f::execveat(d, p, a, e, f);\n}\n",
            2,
        ),
        ("fn go() { libc ::\n    execvP(p, a); }\n", 2),
        ("use libc::execve;\nfn go() { execve(p, a, e); }\n", 2),
        (
            "use libc::execve;\nfn go() { let execve = 1; self::execve(p, a, e); }\n",
            2,
        ),
        ("use nix::unistd as u;\nfn go() { u::execv(p, a); }\n", 2),
        ("use libc::*;\nfn go() { execvP(p, a); }\n", 2),
    ] {
        fs::write(dir.join("crates/x/src/b.rs"), planted).expect("planted");
        for kind in [Check::SpawnAllowlist, Check::OneSpawner] {
            let wrong = check(&dir, kind).expect("violations");
            assert_eq!(wrong.len(), 1, "{planted}: {wrong:?}");
            assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/b.rs"));
            assert_eq!(wrong[0].line, Some(line), "{planted}");
        }
    }
    let entry = "\n[[site]]\nfile = \"crates/x/src/b.rs\"\nfunctions = { go = 1 }\n\
                 reason = \"r\"\npermanent = \"fixture\"\n";
    let spawn = fs::read_to_string(dir.join("guard/spawn-allowlist.toml")).expect("list");
    fs::write(dir.join("guard/spawn-allowlist.toml"), spawn + entry).expect("list");
    fs::write(dir.join("guard/one-spawner.toml"), entry).expect("list");
    assert_eq!(check(&dir, Check::SpawnAllowlist), Some(vec![]));
    assert_eq!(check(&dir, Check::OneSpawner), Some(vec![]));
    fs::remove_dir_all(dir).unwrap();
}

/// `mdkg guard --json` in `dir`: its exit code and envelope.
fn guard_cmd(dir: &Path, args: &[&str]) -> (i32, serde_json::Value) {
    guard_cmd_at(dir, args, "")
}

fn guard_cmd_at(dir: &Path, args: &[&str], now_ms: &str) -> (i32, serde_json::Value) {
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(dir)
        .arg("guard")
        .args(args)
        .arg("--json")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("CODEX_HOME", dir.join(".codex"))
        .env("MDKG_NOW_MS", now_ms)
        .output()
        .expect("run mdkg guard");
    let value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    (out.status.code().expect("an exit code"), value)
}

const LAYER_POLICY: &str = r#"
[rank]
format = 0
git = 0
kernel = 1
front = 2
[allow]
front = { targets = ["kernel"], permanent = "fixture" }
kernel = { targets = ["format"], permanent = "fixture" }
"#;

const LAYER_EXCEPTION: &str = r#"
[[exception]]
from = "format"
to = "front"
owner = "task-01a1f4db-d024-70a2-9757-6e718600c917"
expires = 2099-01-01
"#;

const TEST_OWNER: &str = "task-01a1f4db-d024-70a2-9757-6e718600c917";

#[test]
fn guard_refuses_invalid_ownership_and_accepts_both_schemas() {
    let dir = guarded();
    let manifest = dir.join("guard/spawn-allowlist.toml");
    let site = r#"[[site]]
file = "crates/x/src/a.rs"
functions = { run = 1 }
reason = "a planted site"
"#;
    let owner = format!("owner = {TEST_OWNER:?}\n");
    for (fields, diagnostic) in [
        (String::new(), "owner"),
        (
            "owner = \"task-01a1f4db-d024\"\nexpires = 2099-01-01\n".into(),
            "owner",
        ),
        (
            owner.replace("task-", "goal-") + "expires = 2099-01-01\n",
            "owner",
        ),
        (owner.clone(), "expires"),
        (format!("{owner}expires = 2099-02-29\n"), "invalid TOML"),
        (
            format!("{owner}expires = 2099-01-01T00:00:00Z\n"),
            "expires",
        ),
        ("permanent = \" \"\n".into(), "reason"),
        (
            format!("{owner}expires = 2099-01-01\npermanent = \"because\"\n"),
            "either",
        ),
    ] {
        fs::write(&manifest, format!("{site}{fields}")).expect("write site");
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 1, "{fields}: {report}");
        let error = &report["diagnostics"][0];
        assert_eq!(error["code"], "guard.config_invalid", "{report}");
        assert_eq!(error["path"], "guard/spawn-allowlist.toml", "{report}");
        assert!(
            error["message"].as_str().unwrap().contains(diagnostic),
            "{report}"
        );
    }
    for fields in [
        format!("{owner}expires = 2099-01-01\n"),
        "permanent = \"because\"\n".into(),
    ] {
        fs::write(&manifest, format!("{site}{fields}")).expect("write site");
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 0, "{report}");
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn guard_rejects_expired_entries_even_without_measurements() {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"git-spawn-budgets\", \"layers\"]\n",
    )
    .expect("guard.toml");
    fs::write(
        dir.join("guard/git-spawn-budgets.toml"),
        format!("[[budget]]\ncommand = \"list\"\nceiling = 0\nreason = \"r\"\nowner = {TEST_OWNER:?}\nexpires = 2000-01-01\n"),
    ).expect("expired budget");
    let owned_target =
        format!("[\"kernel\", {{ to = \"git\", owner = {TEST_OWNER:?}, expires = 2000-01-01 }}]");
    fs::write(
        dir.join("guard/layers.toml"),
        format!(
            "{}{}",
            LAYER_POLICY.replace("[\"kernel\"]", &owned_target),
            LAYER_EXCEPTION.replace("2099-01-01", "2000-01-01")
        ),
    )
    .expect("expired layer allowances");
    // 2000-01-01 23:59:59.999 UTC still falls on the expiry date.
    let (code, report) = guard_cmd_at(&dir, &[], "946771199999");
    assert_eq!(code, 0, "{report}");
    let (code, report) = guard_cmd_at(&dir, &[], "946771200000");
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["data"]["violations"], 3, "{report}");
    let found = report["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|check| {
            assert_eq!(check["status"], "failed", "{report}");
            check["violations"].as_array().unwrap()
        })
        .map(|v| {
            assert!(
                v["message"]
                    .as_str()
                    .unwrap()
                    .contains("expired on 2000-01-01"),
                "{v}"
            );
            v["entry"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(found, ["list", "front -> git", "format -> front"]);
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// `guarded()` with the `not-moved` check enabled, its list (at
/// [`guard::NOT_MOVED`]) holding `rows`, and one CLI module holding op
/// logic, listed in cli-op-modules.txt with `module`'s lifetime.
fn listed_rows(rows: &str, module: &str) -> common::temp::Root {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"cli-op-modules\", \"not-moved\"]\n",
    )
    .expect("guard.toml");
    let list = dir.join(guard::NOT_MOVED);
    fs::create_dir_all(list.parent().expect("a folder")).expect("registry folder");
    fs::write(list, rows).expect("not-moved list");
    let cli = dir.join("crates/mdkg-cli/src");
    fs::create_dir_all(&cli).expect("CLI sources");
    fs::write(cli.join("new.rs"), "use mdkg_graph::GraphError;\n").expect("CLI op logic");
    fs::write(
        dir.join("guard/cli-op-modules.txt"),
        format!("# a module\ncrates/mdkg-cli/src/new.rs {module}\n"),
    )
    .expect("module list");
    dir
}

/// T2 R1: each row of the two lists carries an owner task and an expiry
/// (or a permanent reason) on its line, which `mdkg guard` checks as it
/// checks guard/*.toml entries: an unowned or malformed row refuses, and
/// an expired one fails, in either list.
#[test]
fn guard_holds_list_rows_to_an_owner_and_an_expiry() {
    let dated = |date: &str| format!("{{ owner = {TEST_OWNER:?}, expires = {date} }}");
    let live = dated("2099-01-01");
    for (rows, module, path, diagnostic) in [
        ("x.op\n".to_owned(), live.clone(), guard::NOT_MOVED, "owner"),
        (
            format!("x.op {}\n", live.replace("expires", "expire")),
            live.clone(),
            guard::NOT_MOVED,
            "`expire`",
        ),
        (
            "x.op owner = \"task\"\n".to_owned(),
            live.clone(),
            guard::NOT_MOVED,
            "lifetime",
        ),
        (
            format!("x.op {live}\nx.op {live}\n"),
            live.clone(),
            guard::NOT_MOVED,
            "twice",
        ),
        (
            format!("x.op {live}\n"),
            String::new(),
            "guard/cli-op-modules.txt",
            "owner",
        ),
        (
            format!("x.op {live}\n"),
            format!("{{ owner = {TEST_OWNER:?} }}"),
            "guard/cli-op-modules.txt",
            "expires",
        ),
    ] {
        let dir = listed_rows(&rows, &module);
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 1, "{rows} {module}: {report}");
        let error = &report["diagnostics"][0];
        assert_eq!(error["code"], "guard.config_invalid", "{report}");
        assert_eq!(error["path"], path, "{report}");
        assert!(
            error["message"].as_str().unwrap().contains(diagnostic),
            "{report}"
        );
        fs::remove_dir_all(dir).expect("remove fixture");
    }

    // Owned rows pass, a comment after the lifetime included, and so does
    // a permanent one.
    let rows = format!("# ops\nx.op {live} # its task\ny.op {{ permanent = \"fixture\" }}\n");
    let dir = listed_rows(&rows, &live);
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{report}");
    fs::remove_dir_all(dir).expect("remove fixture");

    // An expired fixture row fails in each list, from the day after its
    // date (2000-01-01 23:59:59.999 UTC still falls on it).
    let expired = dated("2000-01-01");
    let dir = listed_rows(&format!("x.op {expired}\ny.op {live}\n"), &expired);
    let (code, report) = guard_cmd_at(&dir, &[], "946771199999");
    assert_eq!(code, 0, "{report}");
    let (code, report) = guard_cmd_at(&dir, &[], "946771200000");
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["data"]["violations"], 2, "{report}");
    let found = report["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|check| {
            assert_eq!(check["status"], "failed", "{report}");
            check["violations"].as_array().unwrap()
        })
        .map(|v| {
            let message = v["message"].as_str().unwrap();
            assert!(message.contains("expired on 2000-01-01"), "{v}");
            assert!(message.contains(TEST_OWNER), "{v}");
            (v["rule"].as_str().unwrap(), v["entry"].as_str().unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        [
            ("cli-op-modules.txt", "crates/mdkg-cli/src/new.rs"),
            ("not_moved.txt", "x.op")
        ]
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// The one `not-moved` violation `mdkg guard --base <base>` reports for
/// `rows` in the not-moved list, or None when it passes.
fn list_growth(dir: &Path, base: &str, rows: &str) -> Option<String> {
    fs::write(dir.join(guard::NOT_MOVED), rows).expect("list rows");
    let (code, report) = guard_cmd(dir, &["--base", base]);
    if code == 0 {
        return None;
    }
    assert_eq!(code, 2, "{rows}: {report}");
    assert_eq!(report["data"]["violations"], 1, "{report}");
    let violation = &report["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["name"] == "not-moved")
        .expect("the not-moved check")["violations"][0];
    assert!(
        violation["message"]
            .as_str()
            .expect("a message")
            .contains("DECISION:"),
        "{report}"
    );
    Some(violation["entry"].as_str().expect("an entry").to_owned())
}

/// With `--base`, a list row is growth when it's new, or when its expiry
/// extends, it changes owner or it becomes permanent; a removed row is
/// not. A base from before T2, with bare names and no `not-moved` check,
/// is still compared: the registry's list is read from it (T2 review 1
/// F1), so a row added against it is growth too.
#[test]
fn guard_base_ratchets_list_rows_and_their_lifetimes() {
    let dated = |date: &str| format!("{{ owner = {TEST_OWNER:?}, expires = {date} }}");
    let live = dated("2099-01-01");
    let dir = listed_rows(&format!("x.op {live}\ny.op {live}\n"), &live);
    let config = fs::read_to_string(dir.join("guard.toml")).expect("guard.toml");
    // The base, before T2: no not-moved check, and bare rows in both lists.
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"cli-op-modules\"]\n",
    )
    .expect("base guard.toml");
    fs::write(dir.join(guard::NOT_MOVED), "x.op\ny.op\n").expect("pre-T2 not-moved list");
    let modules = dir.join("guard/cli-op-modules.txt");
    fs::write(&modules, "crates/mdkg-cli/src/new.rs\n").expect("pre-T2 module list");
    init_baseline(&dir);
    fs::write(dir.join("guard.toml"), &config).expect("enable not-moved");
    fs::write(&modules, format!("crates/mdkg-cli/src/new.rs {live}\n")).expect("owned module");
    let both = format!("x.op {live}\ny.op {live}\n");
    assert_eq!(list_growth(&dir, "HEAD", &both), None);
    assert_eq!(list_growth(&dir, "HEAD", &format!("x.op {live}\n")), None);
    assert_eq!(
        list_growth(&dir, "HEAD", &format!("{both}z.op {live}\n")).as_deref(),
        Some("z.op"),
        "a row added against a pre-T2 base"
    );
    fs::write(dir.join(guard::NOT_MOVED), &both).expect("owned rows");
    baseline_git(&dir, &["commit", "-am", "Owners on every row"]);

    let other_owner = "task-01a1f4db-e589-72f8-9fd0-6c71745839a3";
    for (rows, grown) in [
        (format!("x.op {live}\n"), None),
        (format!("x.op {}\ny.op {live}\n", dated("2098-01-01")), None),
        (
            format!("x.op {}\ny.op {live}\n", dated("2099-01-02")),
            Some("x.op"),
        ),
        (
            format!(
                "x.op {}\ny.op {live}\n",
                live.replace(TEST_OWNER, other_owner)
            ),
            Some("x.op"),
        ),
        (
            format!("x.op {{ permanent = \"fixture\" }}\ny.op {live}\n"),
            Some("x.op"),
        ),
        (format!("{both}z.op {live}\n"), Some("z.op")),
    ] {
        let found = list_growth(&dir, "HEAD", &rows);
        match grown {
            None => assert_eq!(found, None, "{rows}"),
            Some(entry) => assert!(
                found.as_deref().is_some_and(|f| f.starts_with(entry)),
                "{rows}: {found:?}"
            ),
        }
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// A base that turned not-moved off after T2 (its rows carry lifetimes)
/// compares against an empty list when HEAD turns it back on, like any
/// re-enabled check: rows added or extended while it was off are growth
/// (root D1, T2 review 2 F4). Only the pre-T2 shape, bare names with no
/// lifetime, compares against the base's list.
#[test]
fn guard_base_ratchets_a_reenabled_not_moved_list_from_empty() {
    let live = format!("{{ owner = {TEST_OWNER:?}, expires = 2099-01-01 }}");
    let dir = listed_rows(&format!("x.op {live}\n"), &live);
    let config = dir.join("guard.toml");
    let enabled = fs::read_to_string(&config).expect("guard.toml");
    let off = "baselines = \"guard\"\nchecks = [\"cli-op-modules\"]\n";
    // The base: not-moved off (with a DECISION:), its row added while off.
    fs::write(&config, off).expect("not-moved off");
    init_baseline(&dir);
    fs::write(&config, &enabled).expect("not-moved back on");
    assert_eq!(
        list_growth(&dir, "HEAD", &format!("x.op {live}\n")).as_deref(),
        Some("x.op"),
        "a row listed while the check was off"
    );
    // The same row, bare, with the check off, is the pre-T2 shape: the
    // base's list is compared against, so it's no growth.
    fs::write(&config, off).expect("not-moved off");
    fs::write(dir.join(guard::NOT_MOVED), "x.op\n").expect("bare row");
    baseline_git(&dir, &["commit", "-am", "A pre-T2 base"]);
    fs::write(&config, &enabled).expect("not-moved back on");
    assert_eq!(list_growth(&dir, "HEAD", &format!("x.op {live}\n")), None);
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// guard.toml takes no path for the not-moved list: guard and the op
/// registry's test read the one file at [`guard::NOT_MOVED`] (T2 review
/// 1 F2), so guard can't be pointed at another, emptier list.
#[test]
fn the_not_moved_list_has_one_path() {
    let dir = listed_rows("", "{ permanent = \"fixture\" }");
    let config = dir.join("guard.toml");
    let text = fs::read_to_string(&config).expect("guard.toml");
    fs::write(&config, format!("not_moved = \"other.txt\"\n{text}")).expect("a path key");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "guard.config_invalid",
        "{report}"
    );
    fs::write(&config, text).expect("restore guard.toml");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{report}");
    let check = report["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "not-moved")
        .cloned()
        .unwrap();
    assert_eq!(check["baseline"], guard::NOT_MOVED, "{report}");
    fs::remove_dir_all(dir).expect("remove fixture");
}

fn baseline_git(dir: &Path, args: &[&str]) {
    let out = common::without_launcher_env(&mut Command::new("git"))
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Guard fixture")
        .env("GIT_AUTHOR_EMAIL", "guard@example.invalid")
        .env("GIT_COMMITTER_NAME", "Guard fixture")
        .env("GIT_COMMITTER_EMAIL", "guard@example.invalid")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_baseline(dir: &Path) {
    common::test_git::init(dir, "baseline");
    baseline_git(dir, &["add", "."]);
    baseline_git(dir, &["commit", "-m", "Baseline"]);
}

const SCRIPT_CONFIG: &str = "baselines = \"guard\"\nchecks = [\"script-files\"]\n";
const SCRIPT_BASELINE: &str = "guard/script-files.toml";

fn script_repo(rows: &str) -> common::temp::Root {
    let dir = common::temp::dir("mdkg-guard-scripts");
    fs::create_dir(dir.join("guard")).expect("create fixture directory");
    fs::write(dir.join("guard.toml"), SCRIPT_CONFIG).expect("write fixture file");
    fs::write(dir.join(SCRIPT_BASELINE), rows).expect("write fixture file");
    dir
}

fn script_row(path: &str) -> String {
    format!(
        "[[script]]\npath = \"{path}\"\nowner = \"task-01a1e576-4087-7187-aac0-ca880d61fc79\"\nexpires = 2099-01-01\n"
    )
}

#[test]
fn script_files_classifies_only_indexed_regular_files_and_reports_folder_totals() {
    let dir = script_repo("");
    fs::create_dir(dir.join("tools")).expect("create fixture directory");
    fs::write(dir.join("tools/job.sh"), "no shebang needed\n").expect("write fixture file");
    fs::write(dir.join("runner"), "#!/usr/bin/env sh\n").expect("write fixture file");
    fs::write(dir.join("ordinary"), "#").expect("write fixture file");
    fs::write(dir.join("other.txt"), "#!/usr/bin/env sh\n").expect("write fixture file");
    init_baseline(&dir);
    fs::write(dir.join("untracked.py"), "#!/usr/bin/env python3\n").expect("write fixture file");
    std::os::unix::fs::symlink("runner", dir.join("link.sh")).expect("create fixture symlink");
    std::os::unix::fs::symlink("runner", dir.join("link")).expect("create fixture symlink");
    baseline_git(&dir, &["add", "link", "link.sh"]);

    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{report}");
    let ds = report["diagnostics"].as_array().expect("diagnostics array");
    assert_eq!(ds.len(), 2, "{report}");
    for (d, path) in ds.iter().zip(["runner", "tools/job.sh"]) {
        assert_eq!(d["code"], "guard.violation", "{report}");
        assert_eq!(d["path"], path, "{report}");
    }
    assert_eq!(
        report["data"]["checks"][0]["counts"],
        serde_json::json!({".": 1, "tools": 1})
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_classifies_the_indexed_shebang_in_loose_and_packed_blobs() {
    let dir = script_repo("");
    let staged = dir.join("staged-runner");
    let working = dir.join("working-runner");
    fs::write(&staged, "plain text\n").expect("write tracked file");
    fs::write(&working, "plain text\n").expect("write tracked file");
    init_baseline(&dir);
    fs::write(&staged, "#!/bin/sh\n").expect("write script");
    baseline_git(&dir, &["add", "staged-runner"]);
    fs::write(&staged, "plain text\n").expect("hide the shebang in the worktree");
    fs::write(&working, "#!/bin/sh\n").expect("add an unstaged shebang");
    fs::write(dir.join("intent-to-add"), "#!/bin/sh\n").expect("write unstaged new script");
    baseline_git(&dir, &["add", "-N", "intent-to-add"]);

    let check = || {
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 2, "{report}");
        let diagnostics = report["diagnostics"].as_array().expect("diagnostics");
        assert_eq!(diagnostics.len(), 1, "{report}");
        assert_eq!(diagnostics[0]["code"], "guard.violation", "{report}");
        assert_eq!(diagnostics[0]["path"], "staged-runner", "{report}");
        assert_eq!(report["data"]["checks"][0]["counts"]["."], 1);
    };
    check();
    baseline_git(&dir, &["commit", "-m", "Store the script blob in history"]);
    baseline_git(&dir, &["gc", "--prune=now"]);
    fs::remove_file(&staged).expect("remove the working copy");
    check();
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_library_guard_reads_linked_worktree_index_in_process() {
    let dir = script_repo("");
    init_baseline(&dir);
    baseline_git(&dir, &["worktree", "add", "-b", "candidate", "linked"]);
    let linked = dir.join("linked");
    fs::write(linked.join("staged.sh"), "").expect("write staged script");
    baseline_git(&linked, &["add", "staged.sh"]);

    let report = mdkg_git::children::without_spawn(|| {
        guard::check_repository(&linked, &guard::GuardRequest::default())
    })
    .expect("the guard starts no Git process");
    let data = report.data.expect("script guard data");
    assert_eq!(data.violations, 1, "{:?}", report.diagnostics);
    assert_eq!(
        data.checks[0].violations[0].path.as_deref(),
        Some("staged.sh")
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_refuses_equal_count_substitution_and_removed_or_stale_rows() {
    let dir = script_repo(&script_row("old.sh"));
    fs::write(dir.join("old.sh"), "").expect("write fixture file");
    init_baseline(&dir);
    assert_eq!(guard_cmd(&dir, &[]).0, 0);

    fs::write(dir.join(SCRIPT_BASELINE), "").expect("write fixture file");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["diagnostics"][0]["path"], "old.sh", "{report}");

    fs::write(dir.join(SCRIPT_BASELINE), script_row("old.sh")).expect("write fixture file");
    baseline_git(&dir, &["rm", "--cached", "old.sh"]);
    fs::write(dir.join("new.sh"), "").expect("write fixture file");
    baseline_git(&dir, &["add", "new.sh"]);
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["data"]["violations"], 2, "{report}");
    let ds = report["diagnostics"].as_array().expect("diagnostics array");
    assert_eq!(ds[0]["path"], "new.sh", "{report}");
    assert!(
        ds[1]["message"]
            .as_str()
            .expect("diagnostic message")
            .contains("stale baseline row: old.sh"),
        "{report}"
    );
    assert_eq!(report["data"]["checks"][0]["counts"]["."], 1);
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_growth_requires_its_own_decision_and_shrinking_is_free() {
    let dir = script_repo(&script_row("old.sh"));
    fs::write(dir.join("old.sh"), "").expect("write fixture file");
    init_baseline(&dir);
    baseline_git(&dir, &["checkout", "-b", "candidate"]);
    baseline_git(&dir, &["rm", "old.sh"]);
    fs::write(dir.join(SCRIPT_BASELINE), "").expect("write fixture file");
    assert_eq!(guard_cmd(&dir, &["--base", "baseline"]).0, 0);

    fs::write(dir.join("new.sh"), "").expect("write fixture file");
    fs::write(dir.join(SCRIPT_BASELINE), script_row("new.sh")).expect("write fixture file");
    baseline_git(&dir, &["add", "."]);
    baseline_git(
        &dir,
        &[
            "commit",
            "-m",
            "Replace a script",
            "-m",
            "DECISION: [count] unrelated growth",
        ],
    );
    assert_eq!(guard_cmd(&dir, &[]).0, 0);
    for legacy in [None, Some("DECISION: unrelated legacy approval")] {
        if let Some(message) = legacy {
            baseline_git(&dir, &["commit", "--allow-empty", "-m", message]);
        }
        let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
        assert_eq!(code, 2, "{report}");
        let error = &report["diagnostics"][0];
        assert_eq!(error["code"], "guard.violation", "{report}");
        let message = error["message"].as_str().expect("diagnostic message");
        assert!(
            message.contains("new.sh") && message.contains("DECISION: [script-files]"),
            "{report}"
        );
    }
    baseline_git(
        &dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "DECISION: script-files allow new.sh",
        ],
    );
    let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["data"]["base"]["approved"],
        serde_json::json!(["owner", "split", "count", "expiry", "script-files"])
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_initial_inventory_requires_decision() {
    let dir = script_repo("");
    fs::remove_file(dir.join("guard.toml")).expect("no previous guard configuration");
    fs::remove_file(dir.join(SCRIPT_BASELINE)).expect("remove script baseline");
    fs::write(dir.join("legacy.sh"), "").expect("write fixture file");
    init_baseline(&dir);
    baseline_git(&dir, &["checkout", "-b", "candidate"]);
    fs::write(dir.join("guard.toml"), SCRIPT_CONFIG).expect("write fixture file");
    fs::write(dir.join(SCRIPT_BASELINE), script_row("legacy.sh")).expect("write fixture file");
    let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{report}");
    let message = report["diagnostics"][0]["message"]
        .as_str()
        .expect("diagnostic message");
    assert!(
        message.contains("legacy.sh") && message.contains("DECISION: [script-files]"),
        "{report}"
    );
    baseline_git(
        &dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "DECISION: [script-files] initial inventory",
        ],
    );
    assert_eq!(guard_cmd(&dir, &["--base", "baseline"]).0, 0);
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_removal_requires_its_own_decision() {
    let dir = script_repo("");
    init_baseline(&dir);
    baseline_git(&dir, &["checkout", "-b", "candidate"]);
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = []\n",
    )
    .expect("disable script-files");
    baseline_git(&dir, &["rm", SCRIPT_BASELINE]);
    fs::write(dir.join("new.sh"), "").expect("add shell script");
    fs::write(dir.join("more.py"), "").expect("add Python script");
    baseline_git(&dir, &["add", "."]);
    baseline_git(
        &dir,
        &[
            "commit",
            "-m",
            "Remove the script guard and add scripts",
            "-m",
            "DECISION: raise an unrelated spawn budget",
        ],
    );

    let base = ["--base", "baseline"];
    let requires_script_decision = |change: &str| {
        let (code, report) = guard_cmd(&dir, &base);
        assert_eq!(code, 1, "{report}");
        let diagnostic = &report["diagnostics"][0];
        assert_eq!(diagnostic["code"], "guard.config_invalid", "{report}");
        let message = diagnostic["message"].as_str().expect("diagnostic message");
        assert!(
            message.contains(change) && message.contains("DECISION: [script-files]"),
            "{report}"
        );
    };
    requires_script_decision("disabled script-files");
    fs::write(dir.join("guard.toml"), SCRIPT_CONFIG).expect("restore the check only");
    requires_script_decision("removed guard/script-files.toml");
    baseline_git(&dir, &["restore", "guard.toml"]);
    baseline_git(
        &dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "DECISION: [script-files] retire the script guard",
        ],
    );
    let (code, report) = guard_cmd(&dir, &base);
    assert_eq!(code, 0, "{report}");
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_without_a_repository_does_not_require_an_index() {
    let dir = common::temp::dir("guard-without-repository");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = []\n",
    )
    .expect("configure the guard without script-files");
    let report = guard::check_repository(&dir, &guard::GuardRequest::default());
    assert!(report.failure.is_none(), "{report:?}");

    fs::create_dir(dir.join(".git")).expect("mark the top without creating a repository");
    let sub = dir.join("sub");
    fs::create_dir(&sub).expect("create a nested folder");
    let (code, report) = guard_cmd(&sub, &[]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["data"]["violations"], 0, "{report}");

    init_baseline(&dir);
    fs::write(dir.join(".git/index"), "invalid index").expect("corrupt a real index");
    let (code, report) = guard_cmd(&sub, &[]);
    assert_eq!(code, 4, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "io.read_failed",
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_refuses_a_disabled_check_and_missing_baseline() {
    let dir = script_repo("");
    init_baseline(&dir);
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = []\n",
    )
    .expect("write guard config");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "guard.violation",
        "{report}"
    );
    assert_eq!(report["diagnostics"][0]["path"], "guard.toml", "{report}");

    fs::write(dir.join("guard.toml"), SCRIPT_CONFIG).expect("write fixture file");
    fs::remove_file(dir.join(SCRIPT_BASELINE)).expect("remove script baseline");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "guard.config_invalid",
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_refuses_to_hide_an_indexed_baseline_by_switching_folders() {
    let dir = script_repo("");
    fs::rename(dir.join("guard"), dir.join("policy")).expect("move fixture baseline");
    fs::write(
        dir.join("guard.toml"),
        SCRIPT_CONFIG.replace("guard", "policy"),
    )
    .expect("select fixture baseline");
    init_baseline(&dir);
    fs::write(dir.join("added.sh"), "").expect("add script");
    baseline_git(&dir, &["add", "added.sh"]);
    fs::remove_file(dir.join("policy/script-files.toml")).expect("leave old baseline staged");
    fs::create_dir(dir.join("other")).expect("create alternate baseline folder");

    for enabled in [false, true] {
        let checks = if enabled {
            fs::write(dir.join("other/script-files.toml"), script_row("added.sh"))
                .expect("write alternate baseline");
            "[\"script-files\"]"
        } else {
            "[]"
        };
        fs::write(
            dir.join("guard.toml"),
            format!("baselines = \"other\"\nchecks = {checks}\n"),
        )
        .expect("switch configured baseline");
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 2, "{report}");
        assert_eq!(
            report["diagnostics"][0]["code"], "guard.violation",
            "{report}"
        );
        let message = report["diagnostics"][0]["message"]
            .as_str()
            .expect("diagnostic message");
        assert!(message.contains("policy/script-files.toml"), "{report}");
    }
    baseline_git(&dir, &["rm", "--cached", "policy/script-files.toml"]);
    fs::rename(
        dir.join("other/script-files.toml"),
        dir.join("script-files.toml"),
    )
    .expect("move the baseline to the repository root");
    fs::write(dir.join("guard.toml"), SCRIPT_CONFIG.replace("guard", "."))
        .expect("select the moved baseline");
    baseline_git(&dir, &["add", "script-files.toml", "guard.toml"]);
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{report}");
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn script_files_baseline_requires_sorted_unique_paths_and_lifetimes() {
    let dir = script_repo("");
    fs::write(dir.join("one.sh"), "").expect("write fixture file");
    init_baseline(&dir);
    for rows in [
        script_row("two.sh") + &script_row("one.sh"),
        script_row("one.sh") + &script_row("one.sh"),
        script_row("../one.sh"),
        "[[script]]\npath = \"one.sh\"\n".to_owned(),
        "[[script]]\npath = \"one.sh\"\nreason = \" \"\n".to_owned(),
    ] {
        fs::write(dir.join(SCRIPT_BASELINE), rows).expect("write fixture file");
        let (code, report) = guard_cmd(&dir, &[]);
        assert_eq!(code, 1, "{report}");
        assert_eq!(
            report["diagnostics"][0]["code"], "guard.config_invalid",
            "{report}"
        );
    }
    fs::write(
        dir.join(SCRIPT_BASELINE),
        script_row("one.sh").replace("2099-01-01", "2000-01-01"),
    )
    .expect("write script baseline");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{report}");
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .expect("diagnostic message")
            .contains("expired")
    );

    fs::write(
        dir.join(SCRIPT_BASELINE),
        "[[script]]\npath = \"one.sh\"\nreason = \"A parser fixture\"\n",
    )
    .expect("write script baseline");
    assert_eq!(guard_cmd(&dir, &[]).0, 0);
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn linked_guard_checks_a_workspace_outside_mdkg() {
    let dir = common::temp::dir("standalone-guard-workspace");
    fs::create_dir_all(dir.join("apps/worker/src")).unwrap();
    fs::create_dir(dir.join("guard")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"apps/worker\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("apps/worker/Cargo.toml"),
        "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = dir.join("apps/worker/src/lib.rs");
    let allowed = "pub fn launch() { std::process::Command::new(\"worker\"); }\n";
    fs::write(&source, allowed).unwrap();
    let config = dir.join("guard.toml");
    let policy =
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\", \"file-size\", \"layers\"]\n";
    fs::write(&config, format!("{policy}packages = [\"apps/worker\"]\n")).unwrap();
    fs::write(
        dir.join("guard/spawn-allowlist.toml"),
        "[[site]]\nfile = \"apps/worker/src/lib.rs\"\nfunctions = { launch = 1 }\n\
         reason = \"the fixture's worker launcher\"\npermanent = \"one launcher in the fixture\"\n",
    )
    .unwrap();
    fs::write(dir.join("guard/file-size.toml"), "limit = 10\n").unwrap();
    fs::write(dir.join("guard/layers.toml"), "[rank]\nworker = 0\n").unwrap();
    fs::write(dir.join("metadata.json"), cargo_metadata(&dir)).unwrap();
    init_baseline(&dir);

    let options = guard::GuardRequest {
        base: Some("HEAD".into()),
        cargo_metadata: Some("metadata.json".into()),
        ..Default::default()
    };
    let passed = guard::check_repository(&dir, &options);
    assert!(passed.failure.is_none(), "{passed:?}");
    let data = passed.data.unwrap();
    assert_eq!(data.violations, 0);
    assert_eq!(
        data.checks
            .iter()
            .map(|c| (c.baseline.as_str(), c.status.as_str()))
            .collect::<Vec<_>>(),
        [
            ("guard/spawn-allowlist.toml", "passed"),
            ("guard/file-size.toml", "passed"),
            ("guard/layers.toml", "passed"),
        ],
    );
    assert!(!dir.join(".mdkg").exists());

    fs::write(
        &source,
        format!("{allowed}pub fn extra() {{ std::process::Command::new(\"other\"); }}\n"),
    )
    .unwrap();
    fs::write(dir.join("apps/worker/build.rs"), code_of(11)).unwrap();
    fs::write(dir.join("metadata.json"), cargo_metadata(&dir)).unwrap();
    let failed = guard::check_repository(&dir, &options);
    assert_eq!(
        failed.failure,
        Some(mdkg_api::ErrorKind::Validation),
        "{failed:?}"
    );
    let data = failed.data.unwrap();
    assert_eq!(data.violations, 2);
    assert_eq!(
        data.checks[0].violations[0].path.as_deref(),
        Some("apps/worker/src/lib.rs")
    );
    assert_eq!(data.checks[0].violations[0].line, Some(2));
    assert_eq!(
        data.checks[1].violations[0].path.as_deref(),
        Some("apps/worker/build.rs")
    );

    // Dropping the package from coverage cannot hide either violation
    // from a base-relative check.
    fs::write(config, format!("{policy}packages = []\n")).unwrap();
    let refused = guard::check_repository(&dir, &options);
    assert_eq!(
        refused.diagnostics[0].code,
        mdkg_api::Code::GuardConfigInvalid,
        "{refused:?}"
    );
    assert!(refused.diagnostics[0].message.contains("packages"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn linked_guard_confines_reads_and_keeps_parser_input_out_of_diagnostics() {
    use std::os::unix::fs::symlink;

    let fixture = common::temp::dir("guard-boundary");
    let root = fixture.join("repo");
    let outside = fixture.join("outside");
    fs::create_dir_all(root.join("guard")).unwrap();
    fs::create_dir(&outside).unwrap();
    let marker = "private-fixture-text";
    let malformed = format!("{marker} = [\n");
    let policy = "baselines = \"guard\"\nchecks = [\"git-spawn-budgets\"]\n";
    let config = root.join("guard.toml");
    let baseline = root.join("guard/git-spawn-budgets.toml");
    let external = outside.join("git-spawn-budgets.toml");
    fs::write(&external, &malformed).unwrap();
    let refused = |options: &guard::GuardRequest, expected: &str| {
        let report = guard::check_repository(&root, options);
        assert!(report.failure.is_some(), "{report:?}");
        let detail = format!("{report:?}");
        assert!(detail.contains(expected), "{detail}");
        assert!(!detail.contains(marker), "{detail}");
    };
    let options = guard::GuardRequest::default();
    for path in ["../outside", outside.to_str().unwrap()] {
        fs::write(
            &config,
            format!("baselines = {path:?}\nchecks = [\"git-spawn-budgets\"]\n"),
        )
        .unwrap();
        refused(&options, "guard.toml");
    }
    fs::remove_file(&config).unwrap();
    symlink(&external, &config).unwrap();
    refused(&options, "permission denied");
    fs::remove_file(&config).unwrap();
    fs::write(&config, &malformed).unwrap();
    refused(&options, "guard.toml");
    fs::write(&config, policy).unwrap();
    symlink(&external, &baseline).unwrap();
    refused(&options, "permission denied");
    fs::remove_file(&baseline).unwrap();
    fs::write(&baseline, &malformed).unwrap();
    refused(&options, "guard/git-spawn-budgets.toml");
    fs::write(&baseline, "").unwrap();
    let local_baselines = root.join("guard-local");
    fs::rename(root.join("guard"), &local_baselines).unwrap();
    symlink(&outside, root.join("guard")).unwrap();
    refused(&options, "permission denied");
    fs::remove_file(root.join("guard")).unwrap();
    fs::rename(local_baselines, root.join("guard")).unwrap();
    let outside_input = guard::GuardRequest {
        measured: Some(external.to_string_lossy().into_owned()),
        ..Default::default()
    };
    refused(&outside_input, "permission denied");

    init_baseline(&root);
    let include = outside.join("config");
    fs::write(&include, &malformed).unwrap();
    let git_config = root.join(".git/config");
    let original = fs::read_to_string(&git_config).unwrap();
    fs::write(
        git_config,
        format!("{original}\n[include]\npath = {}\n", include.display()),
    )
    .unwrap();
    let base = guard::GuardRequest {
        base: Some("HEAD".into()),
        ..Default::default()
    };
    refused(&base, "permission denied");
    fs::remove_dir_all(fixture).unwrap();
}

#[test]
fn linked_guard_scans_a_cargo_target_relocated_out_of_src() {
    use std::os::unix::fs::symlink;

    let dir = common::temp::dir("guard-relocated-target");
    fs::create_dir(dir.join("src")).unwrap();
    fs::create_dir(dir.join("guard")).unwrap();
    let manifest = dir.join("Cargo.toml");
    let package = "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n";
    fs::write(&manifest, package).unwrap();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\"]\npackages = [\".\"]\ntests = [\"lib.rs\"]\n",
    )
    .unwrap();
    fs::write(dir.join("guard/spawn-allowlist.toml"), "").unwrap();
    let source = dir.join("src/lib.rs");
    fs::write(&source, "pub fn run() {}\n").unwrap();
    init_baseline(&dir);
    let options = guard::GuardRequest {
        base: Some("HEAD".into()),
        cargo_metadata: Some("metadata.json".into()),
        ..Default::default()
    };
    let refresh_metadata = || fs::write(dir.join("metadata.json"), cargo_metadata(&dir)).unwrap();
    refresh_metadata();
    assert!(guard::check_repository(&dir, &options).failure.is_none());

    let moved = dir.join("lib.rs");
    fs::rename(source, &moved).unwrap();
    fs::write(manifest, format!("{package}\n[lib]\npath = \"lib.rs\"\n")).unwrap();
    fs::write(
        &moved,
        "pub fn run() { std::process::Command::new(\"worker\"); }\n",
    )
    .unwrap();
    refresh_metadata();
    let failed = guard::check_repository(&dir, &options);
    assert_eq!(
        failed.failure,
        Some(mdkg_api::ErrorKind::Validation),
        "{failed:?}"
    );
    let violations = &failed.data.unwrap().checks[0].violations;
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].path.as_deref(), Some("lib.rs"));

    fs::write(&moved, "mod worker;\n").unwrap();
    fs::write(
        dir.join("worker.rs"),
        "pub fn run() { std::process::Command::new(\"worker\"); }\n",
    )
    .unwrap();
    let failed = guard::check_repository(&dir, &options);
    assert_eq!(
        failed.failure,
        Some(mdkg_api::ErrorKind::Validation),
        "{failed:?}"
    );
    assert_eq!(
        failed.data.unwrap().checks[0].violations[0].path.as_deref(),
        Some("worker.rs")
    );

    let outside = common::temp::dir("guard-external-source");
    fs::write(outside.join("lib.rs"), "pub fn run() {}\n").unwrap();
    fs::remove_file(&moved).unwrap();
    symlink(outside.join("lib.rs"), moved).unwrap();
    let refused = guard::check_repository(&dir, &options);
    assert_eq!(
        refused.diagnostics[0].code,
        mdkg_api::Code::IoReadFailed,
        "{refused:?}"
    );
    fs::remove_dir_all(dir).unwrap();
    fs::remove_dir_all(outside).unwrap();
}

/// Lines 19 and 20 of the scan-roots fixture: a `}` inside a char
/// literal after an escaped quote, and inside a C raw string, before a
/// `#[path]` still inside braces (V4 F8).
const MASK_EDGES: &str = r##"pub mod h { pub fn m(c: char) -> bool { matches!(c, '\''|'}') } #[path = "../../b/src/x.rs"] pub mod x; }
pub mod k { pub const C: &core::ffi::CStr = cr#"a"}"#; #[path = "../../b/src/x.rs"] pub mod x; }
"##;

/// `mask` blanks a literal's contents whatever its escape or prefix: no
/// `}` inside one is left as code, and the code after it is kept (V4 F8).
#[test]
fn mask_blanks_escaped_char_literals_and_c_raw_strings() {
    for literal in [
        r"'\''|'}'",
        r"'\\'|'}'",
        r"'\u{7D}'",
        r##"cr#"}"#"##,
        r##"cr#"a"}"#"##,
        r#"cr"}""#,
    ] {
        let text = format!("let x = {literal}; done");
        let masked = mask(&text);
        assert!(
            !masked.contains(&b'}'),
            "{literal}: {}",
            String::from_utf8_lossy(&masked)
        );
        assert!(masked.ends_with(b"; done"), "{literal}");
    }
}

/// GUARDHOST R1: guard.toml's `scan_roots` name the product folders, as a
/// host with an app beside its crates writes them. The scans read exactly
/// those, a workspace target's source outside them fails `scan-roots`,
/// and `--base` refuses narrowing them.
#[test]
fn linked_guard_scans_exactly_its_scan_roots() {
    let dir = common::temp::dir("guard-scan-roots");
    fs::create_dir(dir.join("guard")).unwrap();
    let members = |extra: &str| {
        format!(
            "[workspace]\nmembers = [\"crates/core\", \"apps/desk/src-tauri\"{extra}]\n\
             resolver = \"3\"\n"
        )
    };
    fs::write(dir.join("Cargo.toml"), members("")).unwrap();
    let package = |path: &str, name: &str, source: &str| {
        fs::create_dir_all(dir.join(path).join("src")).unwrap();
        fs::write(
            dir.join(path).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        fs::write(dir.join(path).join("src/lib.rs"), source).unwrap();
    };
    let quiet = "pub fn run() {}\n";
    let spawns = "pub fn run() { std::process::Command::new(\"x\"); }\n";
    package("crates/core", "core", quiet);
    package("apps/desk/src-tauri", "desk", quiet);
    let roots = "scan_roots = [\"crates/*/src\", \"apps/*/src-tauri/src\"]\n";
    let policy = "baselines = \"guard\"\nchecks = [\"spawn-allowlist\"]\n";
    let config = dir.join("guard.toml");
    fs::write(&config, format!("{policy}{roots}")).unwrap();
    fs::write(dir.join("guard/spawn-allowlist.toml"), "").unwrap();
    let options = guard::GuardRequest {
        cargo_metadata: Some("metadata.json".into()),
        ..Default::default()
    };
    let run = |options: &guard::GuardRequest| {
        fs::write(dir.join("metadata.json"), cargo_metadata(&dir)).unwrap();
        guard::check_repository(&dir, options)
    };
    let results = |report: mdkg_api::Report<guard::GuardData>| {
        let data = report.data.expect("guard data");
        data.checks
            .into_iter()
            .map(|c| {
                let paths = c.violations.into_iter().filter_map(|v| v.path);
                (c.name, c.status, paths.collect::<Vec<_>>())
            })
            .collect::<Vec<_>>()
    };
    let passed = run(&options);
    assert!(passed.failure.is_none(), "{passed:?}");
    assert_eq!(
        results(passed),
        [
            ("scan-roots".into(), "passed".into(), vec![]),
            ("spawn-allowlist".into(), "passed".into(), vec![]),
        ]
    );
    init_baseline(&dir);

    // The app's root is scanned, as the crates' is.
    fs::write(dir.join("apps/desk/src-tauri/src/lib.rs"), spawns).unwrap();
    let failed = run(&options);
    assert_eq!(failed.failure, Some(mdkg_api::ErrorKind::Validation));
    assert_eq!(
        results(failed)[1].2,
        ["apps/desk/src-tauri/src/lib.rs".to_owned()]
    );
    fs::write(dir.join("apps/desk/src-tauri/src/lib.rs"), quiet).unwrap();

    // A package outside the roots fails scan-roots; its code isn't scanned.
    package("tools/gen", "gen", spawns);
    fs::write(dir.join("Cargo.toml"), members(", \"tools/gen\"")).unwrap();
    let failed = run(&options);
    assert_eq!(failed.failure, Some(mdkg_api::ErrorKind::Validation));
    assert_eq!(failed.data.as_ref().unwrap().violations, 1);
    assert_eq!(
        results(failed),
        [
            (
                "scan-roots".into(),
                "failed".into(),
                vec!["tools/gen/src/lib.rs".to_owned()]
            ),
            ("spawn-allowlist".into(), "passed".into(), vec![]),
        ]
    );
    fs::write(dir.join("Cargo.toml"), members("")).unwrap();

    // A #[path] module outside the roots fails scan-roots at its line,
    // alone or in a cfg_attr; one inside them at the top level passes
    // (review 1 F3). One inside braces counts as outside: rustc may take it
    // from a module's folder, so the inline module's compiles
    // crates/core/b/src/x.rs, though read from the file's folder it names
    // crates/b/src/x.rs (review 2 F5), and a raw-identifier module and a
    // macro-built one do the same (V3 F7), and so does one after a `}`
    // in an escaped-quote char literal or a C raw string (V4 F8).
    let lib = dir.join("crates/core/src/lib.rs");
    fs::write(dir.join("crates/core/src/inner.rs"), quiet).unwrap();
    fs::write(dir.join("tools/escaped.rs"), spawns).unwrap();
    fs::create_dir_all(dir.join("crates/b/src")).unwrap();
    fs::write(dir.join("crates/b/src/x.rs"), quiet).unwrap();
    fs::create_dir_all(dir.join("crates/core/b/src")).unwrap();
    fs::write(dir.join("crates/core/b/src/x.rs"), spawns).unwrap();
    fs::write(
        &lib,
        format!("{}{MASK_EDGES}", "#[path = \"inner.rs\"]\nmod inner;\n#[path = \"../../../tools/escaped.rs\"]\nmod escaped;\n\
         #[cfg_attr(unix, path = \"../../../tools/escaped.rs\")]\nmod again;\n\
         pub mod e {\n    #[path = \"../../b/src/x.rs\"]\n    pub mod x;\n}\n\
         pub mod r#f {\n    #[path = \"../../b/src/x.rs\"]\n    pub mod x;\n}\n\
         macro_rules! wrap {\n    ($n:ident) => { pub mod $n { #[path = \"../../b/src/x.rs\"] pub mod x; } };\n}\n\
         wrap!(g);\n"),
    )
    .unwrap();
    let failed = run(&options);
    assert_eq!(failed.failure, Some(mdkg_api::ErrorKind::Validation));
    let data = failed.data.unwrap();
    assert_eq!(data.checks[0].name, "scan-roots");
    let lines: Vec<_> = data.checks[0]
        .violations
        .iter()
        .map(|v| (v.path.as_deref().unwrap(), v.line))
        .collect();
    assert_eq!(
        lines,
        [
            ("crates/core/src/lib.rs", Some(3)),
            ("crates/core/src/lib.rs", Some(5)),
            ("crates/core/src/lib.rs", Some(8)),
            ("crates/core/src/lib.rs", Some(12)),
            ("crates/core/src/lib.rs", Some(16)),
            ("crates/core/src/lib.rs", Some(19)),
            ("crates/core/src/lib.rs", Some(20))
        ]
    );
    fs::write(&lib, quiet).unwrap();
    fs::remove_dir_all(dir.join("crates/b")).unwrap();
    fs::remove_dir_all(dir.join("crates/core/b")).unwrap();

    // With scan roots, file-size reads exactly them too: a build script
    // outside them isn't held to the limit, a file inside is (review 1 F4).
    fs::write(
        &config,
        format!("baselines = \"guard\"\nchecks = [\"file-size\"]\n{roots}"),
    )
    .unwrap();
    fs::write(dir.join("guard/file-size.toml"), "limit = 10\n").unwrap();
    fs::write(dir.join("crates/core/build.rs"), code_of(30)).unwrap();
    let passed = run(&options);
    assert!(passed.failure.is_none(), "{passed:?}");
    fs::write(dir.join("crates/core/src/inner.rs"), code_of(30)).unwrap();
    let failed = run(&options);
    assert_eq!(
        results(failed)[1].2,
        ["crates/core/src/inner.rs".to_owned()]
    );
    fs::remove_file(dir.join("crates/core/build.rs")).unwrap();
    fs::write(dir.join("crates/core/src/inner.rs"), quiet).unwrap();
    fs::write(&config, format!("{policy}{roots}")).unwrap();

    // A linked call keeps guard.toml's parse errors to their code.
    let refused = |text: String, options: &guard::GuardRequest, expected: &str| {
        fs::write(&config, text).unwrap();
        let report = run(options);
        assert!(report.failure.is_some(), "{report:?}");
        assert!(format!("{report:?}").contains(expected), "{report:?}");
    };
    for wrong in [
        format!("{policy}{roots}packages = [\"crates/core\"]\n"),
        format!("{policy}scan_roots = [\"crates/**\"]\n"),
        format!("{policy}scan_roots = [\"../crates/*/src\"]\n"),
    ] {
        refused(wrong, &options, "GuardConfigInvalid");
    }
    refused(
        format!("{policy}{roots}"),
        &guard::GuardRequest::default(),
        "scan_roots require --cargo-metadata",
    );
    let base = guard::GuardRequest {
        base: Some("HEAD".into()),
        ..options.clone()
    };
    refused(
        format!("{policy}scan_roots = [\"crates/*/src\"]\n"),
        &base,
        "scan_roots narrow",
    );
    fs::write(&config, format!("{policy}{roots}")).unwrap();
    assert!(run(&base).failure.is_none());
    fs::remove_dir_all(dir).unwrap();
}

/// GUARDHOST R5: a linked `--base` reads a lane worktree, and a main
/// checkout with links under `.git/mdkg/scratch`: only the folders the
/// source reader opens are held to plain files. A link there, a
/// `commondir` redirect (refused before the folder it names is read),
/// alternates, a worktree whose link back names another checkout, and
/// any name but a commit id, HEAD or a ref under refs/ are refused, and
/// the call drops none of the process's cached reads.
#[test]
fn linked_guard_base_reads_a_lane_worktree_and_a_checkout_with_scratch_links() {
    use std::os::unix::fs::symlink;

    let fixture = common::temp::dir("guard-linked-base");
    let root = fixture.join("repo");
    let outside = fixture.join("outside");
    fs::create_dir_all(root.join("guard")).unwrap();
    fs::create_dir(&outside).unwrap();
    let file = outside.join("file");
    fs::write(&file, "outside\n").unwrap();
    fs::write(
        root.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"git-spawn-budgets\"]\n",
    )
    .unwrap();
    fs::write(root.join("guard/git-spawn-budgets.toml"), "").unwrap();
    init_baseline(&root);
    let scratch = root.join(".git/mdkg/scratch/serve-run/build");
    fs::create_dir_all(&scratch).unwrap();
    symlink(&file, scratch.join("serve.rs")).unwrap();
    symlink(&outside, scratch.join("serve")).unwrap();
    // A shared hooks folder, which the reader never opens.
    fs::rename(root.join(".git/hooks"), fixture.join("hooks")).unwrap();
    symlink(fixture.join("hooks"), root.join(".git/hooks")).unwrap();
    let linked = fixture.join("lane");
    baseline_git(
        &root,
        &["worktree", "add", "-b", "lane", linked.to_str().unwrap()],
    );
    let base = |revision: &str| guard::GuardRequest {
        base: Some(revision.into()),
        ..Default::default()
    };
    let commit = rev_parse(&root, "baseline");
    let fresh = mdkg_git::fresh_reads_count();
    for dir in [&root, &linked] {
        let report = guard::check_repository(dir, &base("baseline"));
        assert!(report.failure.is_none(), "{}: {report:?}", dir.display());
        assert_eq!(report.data.unwrap().base.unwrap().commit, commit);
    }
    assert_eq!(
        mdkg_git::fresh_reads_count(),
        fresh,
        "a linked --base dropped the process's cached reads"
    );

    let refused = |dir: &Path, revision: &str, expected: &str| {
        let report = guard::check_repository(dir, &base(revision));
        assert!(report.failure.is_some(), "{revision}: {report:?}");
        let detail = format!("{report:?}");
        assert!(detail.contains(expected), "{detail}");
    };
    // A linked call names a commit id, HEAD or a ref under refs/, and
    // refuses every other form before resolving it (review 1 F2).
    fs::write(root.join(".git/ORIG_HEAD"), format!("{commit}\n")).unwrap();
    fs::write(
        root.join(".git/refs/heads/sym"),
        "ref: worktrees/lane/HEAD\n",
    )
    .unwrap();
    for dir in [&root, &linked] {
        for named in [
            commit.as_str(),
            &commit[..7],
            "HEAD",
            "baseline",
            "refs/heads/baseline",
        ] {
            let report = guard::check_repository(dir, &base(named));
            assert!(report.failure.is_none(), "{named}: {report:?}");
            assert_eq!(report.data.unwrap().base.unwrap().commit, commit);
        }
        for named in [
            ":guard.toml",
            "HEAD:guard.toml",
            "baseline@{0}",
            "@{-1}",
            "baseline^{/Baseline}",
            "baseline~1",
            "baseline^",
            "worktrees/lane/HEAD",
            "main-worktree/HEAD",
            "sym",
        ] {
            refused(dir, named, "permission denied");
        }
        // A top-level pseudo-ref isn't read.
        refused(dir, "ORIG_HEAD", "names no commit");
    }
    fs::remove_file(root.join(".git/ORIG_HEAD")).unwrap();
    fs::remove_file(root.join(".git/refs/heads/sym")).unwrap();
    // A link where the reader looks: under refs/ or objects/, or a ref at
    // the top. Both checkouts share the common folder.
    for (at, target) in [
        ("refs/heads/linked", &file),
        ("objects/linked", &outside),
        ("ORIG_HEAD", &file),
    ] {
        let at = root.join(".git").join(at);
        symlink(target, &at).unwrap();
        refused(&root, "baseline", "permission denied");
        refused(&linked, "baseline", "permission denied");
        fs::remove_file(at).unwrap();
    }
    for (at, text) in [
        ("commondir", "../outside\n".to_owned()),
        (
            "objects/info/alternates",
            format!("{}\n", outside.display()),
        ),
    ] {
        let at = root.join(".git").join(at);
        fs::write(&at, text).unwrap();
        refused(&root, "baseline", "permission denied");
        fs::remove_file(at).unwrap();
    }
    let back = root.join(".git/worktrees/lane/gitdir");
    let original = fs::read(&back).unwrap();
    let elsewhere = fixture.join("elsewhere/.git");
    fs::write(&back, format!("{}\n", elsewhere.display())).unwrap();
    refused(&linked, "baseline", "permission denied");
    fs::write(&back, original).unwrap();

    // A redirected commondir is refused before anything in the folder it
    // names is read: a writer waiting on a FIFO there would be let go by
    // any reader that opened it (review 1 F1).
    let redirect = fixture.join("redirect/.git");
    for part in ["objects", "refs"] {
        fs::create_dir_all(redirect.join(part)).unwrap();
    }
    fs::write(redirect.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let fifo = redirect.join("config");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let commondir = root.join(".git/worktrees/lane/commondir");
    let kept = fs::read(&commondir).unwrap();
    fs::write(&commondir, format!("{}\n", redirect.display())).unwrap();
    let (opened, waited) = std::sync::mpsc::channel();
    let writer = {
        let fifo = fifo.clone();
        std::thread::spawn(move || {
            let _writer = fs::OpenOptions::new().write(true).open(&fifo);
            opened.send(()).ok();
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    refused(&linked, "baseline", "permission denied");
    let read = waited
        .recv_timeout(std::time::Duration::from_millis(500))
        .is_ok();
    if !read {
        drop(fs::File::open(&fifo).unwrap());
    }
    writer.join().unwrap();
    assert!(!read, "the redirected common folder's config was opened");
    fs::write(&commondir, kept).unwrap();

    // A lane .git naming another repository's worktree folder is refused
    // by its link back before that repository is read: had its config been
    // read, its garbage would fail the parse ("other error"), not the
    // confinement (review 2 F6).
    let other = fixture.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("file"), "x\n").unwrap();
    init_baseline(&other);
    let otherw = fixture.join("otherw");
    baseline_git(
        &other,
        &["worktree", "add", "-b", "otherw", otherw.to_str().unwrap()],
    );
    fs::write(other.join(".git/config"), "[[[ not a git config\n").unwrap();
    let dot_git = linked.join(".git");
    let lane_git = fs::read(&dot_git).unwrap();
    fs::write(
        &dot_git,
        format!(
            "gitdir: {}\n",
            other.join(".git/worktrees/otherw").display()
        ),
    )
    .unwrap();
    refused(&linked, "baseline", "permission denied");
    fs::write(&dot_git, lane_git).unwrap();
    assert!(
        guard::check_repository(&linked, &base("baseline"))
            .failure
            .is_none()
    );
    fs::remove_dir_all(fixture).unwrap();
}

#[test]
fn guard_base_rejects_a_new_owned_cargo_deny_exception() {
    let dir = guarded();
    let policy = dir.join("deny.toml");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"deny-exceptions\"]\n",
    )
    .unwrap();
    let base = "[sources]\nallow-registry = [\"https://github.com/rust-lang/crates.io-index\"]\n";
    fs::write(&policy, base).unwrap();
    init_baseline(&dir);
    assert_eq!(guard_cmd(&dir, &["--base", "HEAD"]).0, 0);
    fs::write(
        &policy,
        format!(
            "{base}allow-git = [\n# exception: owner {TEST_OWNER} expires 2099-12-31\n\
             \"https://fixture.invalid/dependency\",\n]\n"
        ),
    )
    .unwrap();
    assert_eq!(guard_cmd(&dir, &[]).0, 0, "well-formed dated exception");
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["data"]["violations"], 1, "{report}");
    assert!(report.to_string().contains("sources.allow-git"), "{report}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_rejects_weaker_cargo_deny_policy_without_an_exception() {
    let dir = guarded();
    let policy = dir.join("deny.toml");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"deny-exceptions\"]\n",
    )
    .unwrap();
    let base = r#"
[graph]
all-features = true
[bans]
wildcards = "deny"
multiple-versions = "deny"
allow-wildcard-paths = false
[licenses]
allow = ["MIT", "Apache-2.0"]
[sources]
unknown-git = "deny"
unknown-registry = "deny"
"#;
    fs::write(&policy, base).unwrap();
    init_baseline(&dir);
    assert_eq!(guard_cmd(&dir, &["--base", "HEAD"]).0, 0);
    for (before, after, field) in [
        (
            r#"allow = ["MIT", "Apache-2.0"]"#,
            r#"allow = ["MIT", "Apache-2.0", "MPL-2.0"]"#,
            "licenses.allow",
        ),
        (
            r#"unknown-git = "deny""#,
            r#"unknown-git = "allow""#,
            "sources.unknown-git",
        ),
        (
            r#"unknown-registry = "deny""#,
            r#"unknown-registry = "warn""#,
            "sources.unknown-registry",
        ),
        (
            r#"unknown-registry = "deny""#,
            "",
            "sources.unknown-registry",
        ),
        (
            r#"wildcards = "deny""#,
            r#"wildcards = "allow""#,
            "bans.wildcards",
        ),
        (
            r#"multiple-versions = "deny""#,
            "",
            "bans.multiple-versions",
        ),
        (
            "allow-wildcard-paths = false",
            "allow-wildcard-paths = true",
            "bans.allow-wildcard-paths",
        ),
        ("all-features = true", "", "graph.all-features"),
    ] {
        fs::write(&policy, base.replace(before, after)).unwrap();
        let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
        assert_eq!(code, 2, "{field}: {report}");
        assert_eq!(report["data"]["violations"], 1, "{field}: {report}");
        assert!(report.to_string().contains(field), "{report}");
    }
    for allow in [r#"allow = ["Apache-2.0", "MIT"]"#, r#"allow = ["MIT"]"#] {
        fs::write(
            &policy,
            base.replace(r#"allow = ["MIT", "Apache-2.0"]"#, allow),
        )
        .unwrap();
        let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
        assert_eq!(code, 0, "{allow}: {report}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_ratchets_timer_lifetimes() {
    let dir = guarded();
    let timer = dir.join("guard/timer-allowlist.toml");
    fs::write(
        dir.join("crates/x/src/wait.rs"),
        "fn wait() { std::thread::sleep(d); }",
    )
    .unwrap();
    let row =
        "[[site]]\nfile = \"crates/x/src/wait.rs\"\nfunctions = { wait = 1 }\nreason = \"timer\"\n";
    let dated = format!("owner = {TEST_OWNER:?}\nexpires = 2026-12-03");
    fs::write(&timer, format!("{row}{dated}")).unwrap();
    init_baseline(&dir);
    let other_owner = "task-01a1f4db-e589-72f8-9fd0-6c71745839a3";
    for (fields, expected) in [
        (dated.clone(), 0),
        (dated.replace("12-03", "12-02"), 0),
        (dated.replace("2026-12-03", "2099-12-31"), 2),
        ("permanent = \"forever\"".to_owned(), 2),
        (
            dated
                .replace(TEST_OWNER, other_owner)
                .replace("12-03", "12-02"),
            2,
        ),
    ] {
        fs::write(&timer, format!("{row}{fields}")).unwrap();
        let (code, report) = guard_cmd_at(&dir, &["--base", "HEAD"], "946684800000");
        assert_eq!(code, expected, "{fields}: {report}");
        if expected == 2 {
            assert_eq!(report["data"]["violations"], 1, "{report}");
            let diagnostic = report.to_string();
            assert!(
                diagnostic.contains("crates/x/src/wait.rs") && diagnostic.contains("DECISION:"),
                "{report}"
            );
        }
    }
    baseline_git(
        &dir,
        &[
            "commit",
            "-am",
            "DECISION: transfer the timer to its retiring task",
        ],
    );
    let (code, report) = guard_cmd_at(&dir, &["--base", "HEAD^"], "946684800000");
    assert_eq!(code, 0, "{report}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_ratchets_unmeasured_budget_and_layer_lifetimes() {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"git-spawn-budgets\", \"layers\"]\n",
    )
    .unwrap();
    let budget = dir.join("guard/git-spawn-budgets.toml");
    let layers = dir.join("guard/layers.toml");
    let dated = format!("owner = {TEST_OWNER:?}, expires = 2026-12-03");
    let forever = "permanent = \"fixture\"";
    let owned_target = format!("{{ to = \"kernel\", {dated} }}");
    let policy = LAYER_POLICY
        .replace("[\"kernel\"]", &format!("[{owned_target}]"))
        .replace(
            &format!("[\"format\"], {forever}"),
            &format!("[\"format\"], {dated}"),
        )
        + LAYER_EXCEPTION;
    let ordinary = fs::read_to_string(&budget).unwrap();
    fs::write(
        &budget,
        ordinary.replace(forever, &dated.replace(", ", "\n")),
    )
    .unwrap();
    fs::write(&layers, &policy).unwrap();
    init_baseline(&dir);

    // An explicitly dated target can inherit the same constraint with no growth.
    let equivalent = policy
        .replace(&owned_target, "\"kernel\"")
        .replacen(forever, &dated, 1);
    fs::write(&layers, equivalent).unwrap();
    let (code, report) = guard_cmd_at(&dir, &["--base", "HEAD"], "946684800000");
    assert_eq!(code, 0, "{report}");

    fs::write(&budget, ordinary).unwrap();
    fs::write(
        &layers,
        policy
            .replace(&owned_target, "\"kernel\"")
            .replace("2026-12-03", "2099-12-31")
            .replace("2099-01-01", "2099-01-02"),
    )
    .unwrap();
    let (code, report) = guard_cmd_at(&dir, &["--base", "HEAD"], "946684800000");
    assert_eq!(code, 2, "{report}");
    let diagnostics = report["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|check| check["violations"].as_array().unwrap())
        .map(|v| v["message"].as_str().unwrap())
        .collect::<Vec<_>>();
    for entry in ["list", "front -> kernel", "allow.kernel", "format -> front"] {
        assert!(
            diagnostics
                .iter()
                .any(|m| m.contains(entry) && m.contains("DECISION:")),
            "{report}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_ref_refuses_a_replacement_timer_or_a_new_reconcile_mark() {
    let dir = guarded();
    let list = dir.join("guard/timer-allowlist.toml");
    let base = format!(
        "[[site]]\nfile = \"crates/x/src/wait.rs\"\nfunctions = {{ wait = 1 }}\n\
         reason = \"deadline\"\nowner = {TEST_OWNER:?}\nexpires = 2099-01-01\n"
    );
    let source = dir.join("crates/x/src/wait.rs");
    fs::write(&source, "fn wait() { std::thread::sleep(deadline); }\n").unwrap();
    fs::write(&list, &base).unwrap();
    init_baseline(&dir);

    let mark = "reconcile = \"wait\"\nservice = \"watcher\"\n";
    fs::write(&list, format!("{base}{mark}")).unwrap();
    let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{report}");
    assert!(report.to_string().contains("reconcile"), "{report}");

    baseline_git(&dir, &["add", "."]);
    baseline_git(&dir, &["commit", "-m", "A marked baseline for move checks"]);
    fs::write(&list, format!("{base}{}", mark.replace("watcher", "other"))).unwrap();
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 2, "reassigning an existing mark: {report}");

    fs::rename(&source, dir.join("crates/x/src/new.rs")).unwrap();
    let moved = format!("{}{mark}", base.replace("/wait.rs", "/new.rs"));
    fs::write(&list, &moved).unwrap();
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 0, "{report}");

    // A row that moves with another field changed isn't a move. Under
    // the same lifetime its site moves as a row split would (GUARDDECISION
    // R2); under another it's count growth, as a new mark is.
    // The mark moves with it under the same lifetime (review 1 F2), unless
    // it names another service.
    let new_site = "crates/x/src/new.rs: wait = 1";
    let watcher = "crates/x/src/new.rs: reconcile wait for watcher";
    let other = "crates/x/src/new.rs: reconcile wait for another service";
    for (replacement, grown) in [
        (
            moved.replace(TEST_OWNER, "task-01a1f4db-e589-72f8-9fd0-6c71745839a3"),
            vec![(new_site, "count"), (watcher, "count")],
        ),
        (
            moved.replace("2099-01-01", "2099-01-02"),
            vec![(new_site, "count"), (watcher, "count")],
        ),
        (
            moved.replace("deadline", "five second wait"),
            vec![(new_site, "split"), (watcher, "split")],
        ),
        (
            moved.replace("watcher", "another service"),
            vec![(new_site, "split"), (other, "count")],
        ),
        (moved.replace(mark, ""), vec![(new_site, "split")]),
        (
            moved.replace(
                &format!("owner = {TEST_OWNER:?}\nexpires = 2099-01-01"),
                "permanent = \"five second wait\"",
            ),
            vec![(new_site, "count"), (watcher, "count")],
        ),
        (
            format!("{moved}annotation = \"new field\"\n"),
            vec![(new_site, "split"), (watcher, "split")],
        ),
    ] {
        fs::write(&list, &replacement).unwrap();
        let found = growth_kinds(&dir, "HEAD");
        let found: Vec<(&str, &str)> = found
            .iter()
            .map(|(e, k)| (e.as_str(), k.as_str()))
            .collect();
        assert_eq!(found, grown, "{replacement}");
    }
    fs::rename(dir.join("crates/x/src/new.rs"), &source).unwrap();
    fs::write(&list, &base).unwrap();
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 0, "removing just the mark: {report}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn positive_goal_write_budgets_expire_under_the_checkout_gix_task() {
    let dir = guarded();
    let list = "guard/git-spawn-budgets.toml";
    fs::copy(top().join(list), dir.join(list)).unwrap();
    let budgets: toml_edit::DocumentMut =
        fs::read_to_string(dir.join(list)).unwrap().parse().unwrap();
    // A completed migration can lower its ceiling to zero or remove the entry.
    let (_, report) = guard_cmd_at(&dir, &[], "4102444800000"); // 2100-01-01 UTC
    let checks = report["data"]["checks"].as_array().unwrap();
    let budgets_report = checks
        .iter()
        .find(|c| c["name"] == "git-spawn-budgets")
        .unwrap();
    for row in budgets
        .get("budget")
        .and_then(|v| v.as_array_of_tables())
        .into_iter()
        .flatten()
    {
        let command = row["command"].as_str().unwrap();
        if matches!(
            command,
            "goal pause <goal>" | "goal activate <goal>" | "goal done <goal>"
        ) && row["ceiling"].as_integer().unwrap() > 0
        {
            assert!(
                budgets_report["violations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["entry"] == command
                        && v["message"]
                            .as_str()
                            .unwrap()
                            .contains("task-01a1e948-233e-7353-81c6-c948767a9924")),
                "{command}: {budgets_report}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_ref_in_a_linked_checkout_starts_zero_processes() {
    let dir = guarded();
    init_baseline(&dir);
    let linked = dir.join("linked");
    baseline_git(
        &dir,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    // Only the linked worktree's HEAD approves the raised ceiling.
    let budgets = linked.join("guard/git-spawn-budgets.toml");
    let raised = fs::read_to_string(&budgets)
        .unwrap()
        .replace("ceiling = 0", "ceiling = 1");
    fs::write(&budgets, raised).unwrap();
    baseline_git(
        &linked,
        &[
            "commit",
            "-am",
            "Linked head",
            "-m",
            "DECISION: fixture approval",
        ],
    );
    let tally = dir.join("spawn-tally");
    fs::write(&tally, "").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    common::without_launcher_env(&mut cmd)
        .current_dir(&linked)
        .args(["guard", "--base", "baseline"])
        .env("GIT_CEILING_DIRECTORIES", &dir)
        .env(mdkg_git::children::TALLY_ENV, &tally);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&tally).unwrap().len(),
        0,
        "guard --base started a child"
    );

    let refused = cmd.env("MDKG_TRUSTED_WORKTREE", &dir).output().unwrap();
    assert!(
        !refused.status.success(),
        "the linked checkout violated its pin"
    );
    assert_eq!(
        fs::read(&tally).unwrap().len(),
        0,
        "trust refusal started a child"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn guard_base_ref_allows_file_only_moves_and_refuses_a_site_increase() {
    let dir = guarded();
    let baseline = dir.join("guard/spawn-allowlist.toml");
    let site = fs::read_to_string(&baseline).expect("site");
    init_baseline(&dir);

    let moved = site.replace("src/a.rs", "src/b.rs");
    fs::write(&baseline, &moved).expect("list the moved file");
    fs::rename(dir.join("crates/x/src/a.rs"), dir.join("crates/x/src/b.rs")).expect("move source");
    let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 0, "{report}");

    fs::write(&baseline, moved.replace("run = 1", "run = 2")).expect("raise allowance");
    fs::write(
        dir.join("crates/x/src/b.rs"),
        "use std::process::Command;\nfn run() { Command::new(\"a\"); Command::new(\"b\"); }\n",
    )
    .expect("second site");
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{report}");
    let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(
        report["data"]["checks"][0]["violations"][0]["entry"], "crates/x/src/b.rs: run = 2",
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn guard_base_ref_compares_every_list_and_requires_a_decision_since_the_base() {
    let dir = guarded();
    let budgets = dir.join("guard/git-spawn-budgets.toml");
    let layers = dir.join("guard/layers.toml");
    let modules = dir.join("guard/cli-op-modules.txt");
    let config = dir.join("guard.toml");
    let text = fs::read_to_string(&config).expect("guard.toml");
    let base_config = text.replace(
        "\"git-spawn-budgets\"]",
        "\"git-spawn-budgets\", \"layers\"]",
    ) + "tests = [\"first.rs\", \"second.rs\"]\nspawner = [\"runner.rs\"]\n";
    fs::write(&config, &base_config).expect("enable layers");
    const OLD_LAYERS: &str = "[rank]\nformat = 0\nfront = 1\n[allow]\nfront = [\"format\"]\n";
    fs::write(&layers, OLD_LAYERS).expect("pre-G0B layer format");
    common::test_git::init(&dir, "baseline");
    baseline_git(&dir, &["add", "."]);
    baseline_git(&dir, &["commit", "-m", "Baseline"]);

    for (key, before, after) in [
        ("tests", "second.rs", "first.rs"),
        ("spawner", "\"runner.rs\"", "\"runner.rs\", \"runner.rs\""),
    ] {
        fs::write(&config, base_config.replace(before, after)).unwrap();
        let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
        assert_eq!(code, 1, "{report}");
        assert!(
            report.to_string().contains(&format!("{key} grows")),
            "{report}"
        );
    }
    fs::write(&config, &base_config).unwrap();
    let cli = dir.join("crates/mdkg-cli/src");
    fs::create_dir_all(&cli).expect("create CLI scratch source");
    fs::write(cli.join("new.rs"), "use mdkg_graph::GraphError;\n").expect("new CLI op logic");
    fs::write(
        &modules,
        format!("crates/mdkg-cli/src/new.rs {{ owner = {TEST_OWNER:?}, expires = 2099-01-01 }}\n"),
    )
    .expect("allow new module");
    let old_budget = fs::read_to_string(&budgets).expect("baseline budget");
    let new_budget = old_budget.replace("ceiling = 0", "ceiling = 1")
        + &old_budget.replace("command = \"list\"", "command = \"show\"");
    fs::write(&budgets, new_budget).expect("raise one ceiling, add a second command");
    let named_layers = OLD_LAYERS.replace(
        "front = [\"format\"]",
        "front = { targets = [\"format\", \"front\"], permanent = \"fixture\" }",
    );
    fs::write(&layers, format!("{named_layers}{LAYER_EXCEPTION}"))
        .expect("add allowed edge and exception");
    baseline_git(&dir, &["add", "."]);
    baseline_git(&dir, &["commit", "-m", "Growth without a DECISION: line"]);

    let (code, report) = guard_cmd(&dir, &["--base", "HEAD~1"]);
    assert_eq!(code, 2, "{report}");
    let checks = report["data"]["checks"].as_array().unwrap();
    for (name, entries) in [
        ("cli-op-modules", vec!["crates/mdkg-cli/src/new.rs"]),
        ("git-spawn-budgets", vec!["list = 1", "show = 0"]),
        (
            "layers",
            vec!["allowed edge front -> front", "exception format -> front"],
        ),
    ] {
        let check = checks.iter().find(|check| check["name"] == name).unwrap();
        let actual = check["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|violation| violation["entry"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, entries, "{report}");
    }

    baseline_git(
        &dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "Approved growth",
            "-m",
            "DECISION: fixture approval",
        ],
    );
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD~2"]);
    assert_eq!(code, 0, "{report}");
    let expired = LAYER_EXCEPTION.replace("2099-01-01", "2000-01-01");
    fs::write(&layers, format!("{named_layers}{expired}")).expect("approval cannot waive expiry");
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD~2"]);
    assert_eq!(code, 2, "{report}");
    assert_eq!(report["data"]["violations"], 1, "{report}");
    fs::write(&layers, format!("{named_layers}{LAYER_EXCEPTION}")).expect("restore fixture");
    baseline_git(
        &dir,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "A newer HEAD without approval",
        ],
    );
    // The approval is the branch's, wherever it sits since the base
    // (GUARDDECISION R1); a range without it refuses.
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD~3"]);
    assert_eq!(code, 0, "{report}");
    baseline_git(&dir, &["checkout", "-q", "--detach", "HEAD~2"]);
    baseline_git(
        &dir,
        &["commit", "-q", "--allow-empty", "-m", "Not the approval"],
    );
    let (code, report) = guard_cmd(&dir, &["--base", "HEAD~2"]);
    assert_eq!(code, 2, "{report}");
    let (code, report) = guard_cmd(&dir, &["--base", "does-not-exist"]);
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// `git rev-parse <rev>` in the fixture `dir`.
fn rev_parse(dir: &Path, rev: &str) -> String {
    let out = common::without_launcher_env(&mut Command::new("git"))
        .current_dir(dir)
        .args(["rev-parse", "--verify", rev])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git rev-parse");
    assert!(out.status.success(), "{rev}");
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

/// Each violation `mdkg guard --base <base>` reports: its entry, and the
/// kind its message asks a `DECISION: [<kind>]` line for. Empty when it
/// passes.
fn growth_kinds(dir: &Path, base: &str) -> Vec<(String, String)> {
    let (code, report) = guard_cmd(dir, &["--base", base]);
    if code == 0 {
        return Vec::new();
    }
    assert_eq!(code, 2, "{report}");
    report["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .flat_map(|check| check["violations"].as_array().expect("violations"))
        .map(|v| {
            let message = v["message"].as_str().expect("a message");
            let kind = message
                .split_once("DECISION: [")
                .and_then(|(_, rest)| rest.split_once(']'))
                .unwrap_or_else(|| panic!("no kind in {message}"))
                .0;
            (
                v["entry"].as_str().expect("an entry").to_owned(),
                kind.to_owned(),
            )
        })
        .collect()
}

/// GUARDDECISION R1: `--base` reads the DECISION: lines of the branch's
/// own commits, those neither the base nor main reaches. A merge of main
/// on top of the approving commit keeps the approval; main's growth,
/// which the merge brings in, isn't the branch's; and main's own lines
/// approve nothing on the branch.
#[test]
fn guard_base_reads_the_branchs_own_decision_lines_through_a_merge_of_main() {
    let dir = guarded();
    init_baseline(&dir);
    let base = rev_parse(&dir, "HEAD");
    let budgets = dir.join("guard/git-spawn-budgets.toml");
    let raised = fs::read_to_string(&budgets)
        .unwrap()
        .replace("ceiling = 0", "ceiling = 1");
    let candidate = |name: &str, message: &str| {
        baseline_git(&dir, &["checkout", "-q", "-b", name, &base]);
        fs::write(&budgets, &raised).unwrap();
        baseline_git(&dir, &["commit", "-q", "-am", "Raise list", "-m", message]);
    };
    // Main moves on with growth of its own, a new budget and a tests
    // glob, which its own DECISION: line approves.
    baseline_git(&dir, &["checkout", "-q", "-b", "main", &base]);
    let text = fs::read_to_string(&budgets).unwrap();
    fs::write(
        &budgets,
        text.clone() + &text.replace("\"list\"", "\"show\""),
    )
    .unwrap();
    let config = dir.join("guard.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text + "tests = [\"crates/x/src/none.rs\"]\n").unwrap();
    baseline_git(
        &dir,
        &[
            "commit",
            "-q",
            "-am",
            "Main's commit",
            "-m",
            "DECISION: [count] main's own approval",
        ],
    );
    let merge_main = |dir: &Path| {
        baseline_git(
            dir,
            &[
                "merge",
                "-q",
                "--no-ff",
                "main",
                "-m",
                "Merge main into the branch",
            ],
        );
    };

    candidate("approved", "DECISION: [count] fixture approval");
    assert_eq!(growth_kinds(&dir, &base), []);
    merge_main(&dir);
    assert_eq!(growth_kinds(&dir, &base), [], "the merge hides no approval");
    // Against the merged main, the branch's commit is still its own.
    assert_eq!(growth_kinds(&dir, "main"), []);

    candidate("unapproved", "No approval here");
    let grown = vec![("list = 1".to_owned(), "count".to_owned())];
    assert_eq!(growth_kinds(&dir, &base), grown);
    merge_main(&dir);
    // Main's growth came in with the merge, so it isn't the branch's, and
    // main's line approves none of the branch's own.
    assert_eq!(growth_kinds(&dir, &base), grown, "main's line doesn't leak");
    assert_eq!(growth_kinds(&dir, "main"), grown);
    // An empty range approves nothing, HEAD's own line included.
    baseline_git(&dir, &["checkout", "-q", "--detach", "approved^1"]);
    fs::write(&budgets, raised.replace("ceiling = 1", "ceiling = 2")).unwrap();
    let grown = vec![("list = 2".to_owned(), "count".to_owned())];
    assert_eq!(growth_kinds(&dir, "HEAD"), grown);
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// `mdkg guard --base <base>`'s report of the base (`data.base`).
fn base_data(dir: &Path, base: &str) -> serde_json::Value {
    guard_cmd(dir, &["--base", base]).1["data"]["base"].clone()
}

/// GUARDDECISION R1 (review 1 F1): only main is trusted. A merged side
/// branch that isn't on main gets no credit, so its unapproved growth
/// fails even under `--base main`; a candidate merged into an
/// integration head carries its own approval there; and with no main
/// ref, approvals come from the first-parent line and nothing is
/// credited, which the report says.
#[test]
fn guard_base_credits_only_what_main_has() {
    let dir = guarded();
    init_baseline(&dir);
    baseline_git(&dir, &["branch", "main"]);
    let main = rev_parse(&dir, "main");
    let budgets = dir.join("guard/git-spawn-budgets.toml");
    let raised = fs::read_to_string(&budgets)
        .unwrap()
        .replace("ceiling = 0", "ceiling = 1");
    let branch = |name: &str, message: &str| {
        baseline_git(&dir, &["checkout", "-q", "-b", name, "main"]);
        fs::write(&budgets, &raised).unwrap();
        baseline_git(&dir, &["commit", "-q", "-am", "Raise list", "-m", message]);
        rev_parse(&dir, "HEAD")
    };
    let merge = |name: &str| {
        let message = format!("Merge {name}");
        baseline_git(&dir, &["merge", "-q", "--no-ff", name, "-m", &message]);
    };
    let grown = vec![("list = 1".to_owned(), "count".to_owned())];

    // A side parent with the same unapproved growth hides nothing.
    branch("side", "Not on main, not approved");
    branch("unapproved", "Not approved");
    merge("side");
    assert_eq!(growth_kinds(&dir, "main"), grown, "a side parent");

    // A wave's integration head, cut from main, merging a candidate: the
    // candidate's own line counts, and its growth is its own.
    let approving = branch("approved", "DECISION: [count] the candidate's approval");
    baseline_git(&dir, &["checkout", "-q", "-b", "integrate", "main"]);
    merge("approved");
    assert_eq!(growth_kinds(&dir, "main"), [], "an approved candidate");
    let data = base_data(&dir, "main");
    assert_eq!(data["commit"], main.as_str(), "{data}");
    assert_eq!(data["main_ref"], "refs/heads/main", "{data}");
    assert_eq!(data["main"], main.as_str(), "{data}");
    assert_eq!(data["approving"], serde_json::json!([approving]), "{data}");
    assert_eq!(data["approved"], serde_json::json!(["count"]), "{data}");
    assert_eq!(data["credited"], serde_json::json!([]), "{data}");
    // An unapproved candidate in another integration head fails there.
    baseline_git(&dir, &["checkout", "-q", "-b", "integrate-2", "main"]);
    merge("unapproved");
    assert_eq!(growth_kinds(&dir, "main"), grown, "an unapproved candidate");
    baseline_git(&dir, &["checkout", "-q", "integrate"]);

    // mdkg.mainRef names the trusted ref.
    baseline_git(&dir, &["branch", "trunk", "main"]);
    baseline_git(&dir, &["config", "mdkg.mainRef", "trunk"]);
    assert_eq!(base_data(&dir, "main")["main_ref"], "refs/heads/trunk");
    assert_eq!(growth_kinds(&dir, "main"), []);

    // With no main ref: the first-parent line, where the candidate's line
    // isn't, and no credit.
    baseline_git(&dir, &["config", "mdkg.mainRef", "refs/heads/missing"]);
    let data = base_data(&dir, "main");
    assert_eq!(data["main"], serde_json::Value::Null, "{data}");
    assert_eq!(data["approving"], serde_json::json!([]), "{data}");
    assert_eq!(growth_kinds(&dir, "main"), grown, "no main ref");
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&dir)
        .args(["guard", "--base", "main"])
        .env("HOME", &dir)
        .env("MDKG_NOW_MS", "")
        .output()
        .expect("run mdkg guard");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("refs/heads/missing names no commit"),
        "{text}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// GUARDDECISION R2 (review 1 F2): a reconcile mark that moves to another
/// row is a split only between rows of one lifetime; onto a row of
/// another, it's count growth.
#[test]
fn guard_base_moves_a_reconcile_mark_only_under_its_lifetime() {
    let dated = format!("owner = {TEST_OWNER:?}\nexpires = 2099-01-01\n");
    let mark = "reconcile = \"wait\"\nservice = \"watcher\"\n";
    let row = |file: &str, lifetime: &str, mark: &str| {
        format!(
            "[[site]]\nfile = \"crates/x/src/{file}\"\nfunctions = {{ wait = 1 }}\n\
             reason = \"timer\"\n{lifetime}{mark}"
        )
    };
    for (lifetime, kind) in [
        (dated.clone(), "split"),
        ("permanent = \"r\"\n".to_owned(), "count"),
    ] {
        let dir = guarded();
        let timers = dir.join("guard/timer-allowlist.toml");
        for file in ["wait.rs", "other.rs"] {
            fs::write(
                dir.join("crates/x/src").join(file),
                "fn wait() { std::thread::sleep(d); }\n",
            )
            .unwrap();
        }
        let rows = |marked: &str| {
            let (wait, other) = if marked == "wait.rs" {
                (mark, "")
            } else {
                ("", mark)
            };
            row("other.rs", &lifetime, other) + &row("wait.rs", &dated, wait)
        };
        fs::write(&timers, rows("wait.rs")).unwrap();
        init_baseline(&dir);
        fs::write(&timers, rows("other.rs")).unwrap();
        let entry = "crates/x/src/other.rs: reconcile wait for watcher".to_owned();
        assert_eq!(
            growth_kinds(&dir, "HEAD"),
            [(entry, kind.to_owned())],
            "{lifetime}"
        );
        fs::remove_dir_all(dir).expect("remove fixture");
    }
}

/// GUARDDECISION R2: each kind of growth is reported as its kind, and a
/// DECISION: line approves only the kinds its bracket names: `owner`,
/// `expiry`, `split` (sites moved between rows, per function, under one
/// lifetime: root's default B) and `count`. A line with no bracket
/// approves every kind, as before.
#[test]
fn guard_base_approves_only_the_kinds_a_decision_line_names() {
    let dir = guarded();
    let sites = dir.join("guard/spawn-allowlist.toml");
    let timers = dir.join("guard/timer-allowlist.toml");
    let site = |file: &str, functions: &str, lifetime: &str| {
        format!(
            "[[site]]\nfile = \"crates/x/src/{file}\"\nfunctions = {{ {functions} }}\n\
             reason = \"r\"\n{lifetime}\n"
        )
    };
    let fixture = "permanent = \"fixture\"";
    let spawns = |names: &[&str]| {
        let mut code = "use std::process::Command;\n".to_owned();
        for name in names {
            code += &format!("fn {name}() {{ Command::new(\"{name}\"); }}\n");
        }
        code
    };
    let dated = |owner: &str, date: &str| format!("owner = {owner:?}\nexpires = {date}");
    let timer = |lifetime: &str| {
        format!(
            "[[site]]\nfile = \"crates/x/src/wait.rs\"\nfunctions = {{ wait = 1 }}\n\
             reason = \"timer\"\n{lifetime}\n"
        )
    };
    fs::write(dir.join("crates/x/src/a.rs"), spawns(&["run", "go"])).unwrap();
    fs::write(&sites, site("a.rs", "run = 1, go = 1", fixture)).unwrap();
    fs::write(
        dir.join("crates/x/src/wait.rs"),
        "fn wait() { std::thread::sleep(d); }\n",
    )
    .unwrap();
    fs::write(&timers, timer(&dated(TEST_OWNER, "2099-01-01"))).unwrap();
    init_baseline(&dir);
    baseline_git(&dir, &["tag", "base"]);

    let other = "task-01a1f4db-e589-72f8-9fd0-6c71745839a3";
    let split_go = |b_lifetime: &str, go: &[&str]| {
        fs::write(dir.join("crates/x/src/a.rs"), spawns(&["run"])).unwrap();
        fs::write(dir.join("crates/x/src/b.rs"), spawns(go)).unwrap();
        let count = format!("{} = {}", go[0], go.len());
        let b = site("b.rs", &count, b_lifetime);
        fs::write(&sites, site("a.rs", "run = 1", fixture) + &b).unwrap();
    };
    let go_twice = |dir: &Path| {
        fs::write(
            dir.join("crates/x/src/b.rs"),
            "use std::process::Command;\nfn go() { Command::new(\"a\"); Command::new(\"b\"); }\n",
        )
        .unwrap();
    };
    // A case: its name, its change, and each entry it grows (a prefix)
    // with its kind.
    type Case<'a> = (&'a str, Box<dyn Fn() + 'a>, Vec<(&'a str, &'a str)>);
    let cases: Vec<Case> = vec![
        (
            "a new owner, nothing else",
            Box::new(|| fs::write(&timers, timer(&dated(other, "2099-01-01"))).unwrap()),
            vec![("crates/x/src/wait.rs: owner", "owner")],
        ),
        (
            "a later expiry",
            Box::new(|| fs::write(&timers, timer(&dated(TEST_OWNER, "2099-02-01"))).unwrap()),
            vec![("crates/x/src/wait.rs: expires", "expiry")],
        ),
        (
            "made permanent",
            Box::new(|| fs::write(&timers, timer(fixture)).unwrap()),
            vec![("crates/x/src/wait.rs: became permanent", "expiry")],
        ),
        (
            "a new owner and a later expiry",
            Box::new(|| fs::write(&timers, timer(&dated(other, "2099-02-01"))).unwrap()),
            vec![
                ("crates/x/src/wait.rs: owner", "owner"),
                ("crates/x/src/wait.rs: expires", "expiry"),
            ],
        ),
        (
            "go moves to its own row",
            Box::new(|| split_go(fixture, &["go"])),
            vec![("crates/x/src/b.rs: go = 1", "split")],
        ),
        (
            "go moves to a row of another lifetime",
            Box::new(|| split_go(&dated(TEST_OWNER, "2099-01-01"), &["go"])),
            vec![("crates/x/src/b.rs: go = 1", "count")],
        ),
        (
            "go moves and gains a site",
            Box::new(|| {
                split_go(fixture, &["go", "go"]);
                go_twice(&dir);
            }),
            vec![("crates/x/src/b.rs: go = 2", "count")],
        ),
    ];
    for (case, change, grown) in &cases {
        change();
        let found = growth_kinds(&dir, "base");
        assert_eq!(found.len(), grown.len(), "{case}: {found:?}");
        for ((entry, kind), (prefix, expected)) in found.iter().zip(grown) {
            assert!(entry.starts_with(prefix), "{case}: {found:?}");
            assert_eq!(kind, expected, "{case}: {found:?}");
        }
        let kinds: Vec<&str> = grown.iter().map(|(_, kind)| *kind).collect();
        let mut others: Vec<&str> = ["owner", "split", "count", "expiry"]
            .into_iter()
            .filter(|kind| !kinds.contains(kind))
            .collect();
        // Every kind but the ones grown approves nothing here; the kinds
        // grown, named together, approve it, and so does a bare line.
        let all_others = others.join(", ");
        others.push(&all_others);
        let named = kinds.join(", ");
        for (tags, passes) in others
            .iter()
            .map(|tags| (*tags, false))
            .chain([(named.as_str(), true)])
        {
            baseline_git(&dir, &["add", "-A"]);
            let message = format!("DECISION: [{tags}] fixture approval");
            baseline_git(
                &dir,
                &["commit", "-q", "--allow-empty", "-m", case, "-m", &message],
            );
            let found = growth_kinds(&dir, "base");
            assert_eq!(found.is_empty(), passes, "{case}, [{tags}]: {found:?}");
            baseline_git(&dir, &["reset", "-q", "--soft", "HEAD^"]);
        }
        baseline_git(&dir, &["add", "-A"]);
        baseline_git(
            &dir,
            &[
                "commit",
                "-q",
                "-m",
                case,
                "-m",
                "DECISION: fixture approval",
            ],
        );
        assert_eq!(growth_kinds(&dir, "base"), [], "{case}: a bare line");
        baseline_git(&dir, &["reset", "-q", "--hard", "base"]);
        let _ = fs::remove_file(dir.join("crates/x/src/b.rs"));
    }

    // guard.toml's own growth is `count`'s.
    let config = dir.join("guard.toml");
    let grown = fs::read_to_string(&config).unwrap() + "tests = [\"crates/x/src/none.rs\"]\n";
    fs::write(&config, &grown).unwrap();
    baseline_git(
        &dir,
        &[
            "commit",
            "-q",
            "-am",
            "x",
            "-m",
            "DECISION: [split] wrong kind",
        ],
    );
    let (code, report) = guard_cmd(&dir, &["--base", "base"]);
    assert_eq!(code, 1, "{report}");
    assert!(report.to_string().contains("DECISION: [count]"), "{report}");
    baseline_git(
        &dir,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
            "-m",
            "DECISION: [count] r",
        ],
    );
    let (code, report) = guard_cmd(&dir, &["--base", "base"]);
    assert_eq!(code, 0, "{report}");
    fs::remove_dir_all(&dir).expect("remove fixture");
}

fn cargo_metadata(dir: &Path) -> Vec<u8> {
    let out = Command::new(env!("CARGO"))
        .current_dir(dir)
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
        ])
        .output()
        .expect("run cargo metadata");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn guard_with_metadata(dir: &Path) -> (i32, serde_json::Value) {
    fs::write(dir.join("cargo-metadata.json"), cargo_metadata(dir)).expect("metadata file");
    guard_cmd(dir, &["--cargo-metadata", "cargo-metadata.json"])
}

fn write_layer_member(dir: &Path, name: &str, dependencies: &str) {
    let member = dir.join("crates").join(name);
    fs::create_dir_all(member.join("src")).expect("member directory");
    fs::write(member.join("src/lib.rs"), "").expect("lib.rs");
    fs::write(
        member.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependencies}"),
    )
    .expect("member manifest");
}

fn layer_workspace() -> common::temp::Root {
    let dir = common::temp::dir("mdkg-guard-layers");
    common::test_git::init(&dir, "baseline");
    fs::create_dir_all(dir.join("guard")).expect("policy directory");
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"layers\"]\n",
    )
    .expect("guard.toml");
    fs::write(dir.join("guard/layers.toml"), LAYER_POLICY).expect("layer policy");
    fs::write(
        dir.join("Cargo.toml"),
        r#"
[workspace]
members = ["crates/*"]
resolver = "3"
[workspace.dependencies]
ui = { package = "front", path = "crates/front" }
"#,
    )
    .expect("workspace manifest");
    write_layer_member(&dir, "format", "");
    write_layer_member(&dir, "git", "");
    write_layer_member(
        &dir,
        "kernel",
        "[dependencies]\nformat = { path = \"../format\" }",
    );
    write_layer_member(
        &dir,
        "front",
        "[dependencies]\nkernel = { path = \"../kernel\" }",
    );
    dir
}

#[test]
fn a_planted_layer_violation_fails_mdkg_guard() {
    let dir = layer_workspace();
    assert_eq!(guard_with_metadata(&dir).0, 0);

    // A renamed, workspace-inherited dependency under a target's build
    // dependencies is checked even when the target and feature are inactive.
    write_layer_member(
        &dir,
        "git",
        "[target.'cfg(windows)'.build-dependencies]\nui = { workspace = true, optional = true }",
    );
    write_layer_member(
        &dir,
        "kernel",
        "[dependencies]\nformat = { path = \"../format\" }\ngit = { path = \"../git\" }",
    );
    // An upward edge still fails when it appears in [allow].
    fs::write(
        dir.join("guard/layers.toml"),
        format!("{LAYER_POLICY}git = {{ targets = [\"front\"], permanent = \"fixture\" }}\n"),
    )
    .expect("layer policy");
    let (code, report) = guard_with_metadata(&dir);
    assert_eq!(code, 2, "{report}");
    let check = &report["data"]["checks"][0];
    assert_eq!(check["name"], "layers", "{report}");
    assert_eq!(check["status"], "failed", "{report}");
    let wrong = check["violations"].as_array().expect("violations");
    assert_eq!(wrong.len(), 2, "{report}");
    assert_eq!(wrong[0]["rule"], "layers.toml", "{report}");
    assert_eq!(wrong[0]["path"], "crates/git/Cargo.toml", "{report}");
    assert_eq!(wrong[0]["entry"], "git -> front", "{report}");
    assert!(
        wrong[0]["message"].to_string().contains("goes upward"),
        "{report}"
    );
    assert_eq!(wrong[1]["path"], "crates/kernel/Cargo.toml", "{report}");
    assert_eq!(wrong[1]["entry"], "kernel -> git", "{report}");
    assert!(
        wrong[1]["message"].to_string().contains("not listed"),
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn a_layer_exception_requires_an_owner_a_date_and_a_live_edge() {
    let dir = layer_workspace();
    let dev_exception = LAYER_EXCEPTION.replace("[[exception]]", "[[exception]]\nkind = \"dev\"");
    let policy = dir.join("guard/layers.toml");
    write_layer_member(
        &dir,
        "format",
        "[dev-dependencies]\nui = { package = \"front\", path = \"../front\" }",
    );
    assert_eq!(guard_with_metadata(&dir).0, 2);
    fs::write(&policy, format!("{LAYER_POLICY}{dev_exception}")).expect("layer policy");
    assert_eq!(guard_with_metadata(&dir).0, 0);

    // A live exception for the dev edge cannot authorize promotion.
    write_layer_member(
        &dir,
        "format",
        "[dependencies]\nui = { package = \"front\", path = \"../front\" }",
    );
    let (code, report) = guard_with_metadata(&dir);
    assert_eq!(code, 2, "{report}");
    assert!(report.to_string().contains("goes upward"), "{report}");

    for missing in ["owner", "expires"] {
        let text = dev_exception
            .lines()
            .filter(|line| !line.starts_with(missing))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&policy, format!("{LAYER_POLICY}{text}")).expect("layer policy");
        let (code, report) = guard_with_metadata(&dir);
        assert_eq!(code, 1, "{report}");
        let diagnostic = &report["diagnostics"][0];
        assert_eq!(diagnostic["code"], "guard.config_invalid", "{report}");
        assert_eq!(diagnostic["path"], "guard/layers.toml", "{report}");
        assert!(
            diagnostic["message"].to_string().contains(missing),
            "{report}"
        );
    }

    fs::write(&policy, format!("{LAYER_POLICY}{dev_exception}")).expect("layer policy");
    write_layer_member(&dir, "format", "");
    let (code, report) = guard_with_metadata(&dir);
    assert_eq!(code, 2, "{report}");
    let violation = &report["data"]["checks"][0]["violations"][0];
    assert_eq!(violation["entry"], "format -> front", "{report}");
    assert!(
        violation["message"]
            .to_string()
            .contains("unused exception"),
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn a_new_workspace_member_needs_a_layer_rank() {
    let dir = layer_workspace();
    write_layer_member(&dir, "extra", "");
    let check_rank = || {
        let (code, report) = guard_with_metadata(&dir);
        assert_eq!(code, 2, "{report}");
        let violation = &report["data"]["checks"][0]["violations"][0];
        assert_eq!(violation["path"], "crates/extra/Cargo.toml", "{report}");
        assert!(
            violation["message"]
                .to_string()
                .contains("extra has no layer rank"),
            "{report}"
        );
    };
    check_rank();

    // Cargo treats exclude as literal paths and keeps explicitly named members.
    let workspace = dir.join("Cargo.toml");
    for (members, exclude, result) in [
        (r#""crates/*""#, "crates/*", 2),
        (r#""crates/*""#, "crates/extra", 0),
        (r#""crates/*", "crates/extra""#, "crates/extra", 2),
    ] {
        fs::write(
            &workspace,
            format!(
                "[workspace]\nresolver = \"3\"\nmembers = [{members}]\nexclude = [\"{exclude}\"]"
            ),
        )
        .expect("workspace manifest");
        if result == 0 {
            assert_eq!(guard_with_metadata(&dir).0, 0);
        } else {
            check_rank();
        }
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn cargo_workspace_member_patterns_get_the_same_layer_enforcement() {
    let dir = layer_workspace();
    fs::remove_dir_all(dir.join("crates")).expect("replace fixture members");
    fs::write(
        dir.join("guard/layers.toml"),
        "[rank]\nlower = 0\nupper = 1\n",
    )
    .expect("layer policy");
    write_layer_member(&dir, "lower", "");
    write_layer_member(
        &dir,
        "upper",
        "[dependencies]\nlower = { path = \"../lower\" }",
    );
    for pattern in ["crates/*", "./crates/*", "crates/[lu]*"] {
        fs::write(
            dir.join("Cargo.toml"),
            format!("[workspace]\nresolver = \"3\"\nmembers = [\"{pattern}\"]\n"),
        )
        .expect("workspace manifest");
        let metadata = serde_json::from_slice(&cargo_metadata(&dir)).expect("Cargo metadata");
        let wrong = guard::check_layers(&dir, &metadata)
            .expect("layer check")
            .expect("measured layers");
        assert_eq!(wrong.len(), 1, "{pattern}: {wrong:?}");
        assert_eq!(wrong[0].path.as_deref(), Some("crates/upper/Cargo.toml"));
        assert_eq!(wrong[0].entry.as_deref(), Some("upper -> lower"));
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// GUARDHOST R2 and R3: layers.toml's opt-in `[rules]`. `below_only`
/// refuses a same-rank edge even when [allow] lists it; `top_targets`
/// names the only crates the top rank may depend on. An owned exception
/// still passes either, and `--base` holds both rules to only tighten.
#[test]
fn layer_rules_refuse_same_rank_edges_and_limit_the_top_rank() {
    let dir = layer_workspace();
    let policy = dir.join("guard/layers.toml");
    let violations = |expected: i32| {
        let (code, report) = guard_with_metadata(&dir);
        assert_eq!(code, expected, "{report}");
        report["data"]["checks"][0]["violations"]
            .as_array()
            .map(|v| {
                let field = |v: &serde_json::Value, key: &str| v[key].as_str().map(str::to_owned);
                v.iter()
                    .map(|v| (field(v, "entry"), field(v, "path"), field(v, "message")))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    // git -> format stays at rank 0, and [allow] lists it.
    let sideways = "[dependencies]\nformat = { path = \"../format\" }";
    write_layer_member(&dir, "git", sideways);
    let listed =
        format!("{LAYER_POLICY}git = {{ targets = [\"format\"], permanent = \"fixture\" }}\n");
    fs::write(&policy, &listed).unwrap();
    assert!(violations(0).is_empty(), "the rules are opt-in");

    fs::write(&policy, format!("{listed}[rules]\nbelow_only = true\n")).unwrap();
    let wrong = violations(2);
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].0.as_deref(), Some("git -> format"));
    assert_eq!(wrong[0].1.as_deref(), Some("crates/git/Cargo.toml"));
    assert!(wrong[0].2.as_ref().unwrap().contains("below_only"));
    // Listed and unused, it still fails.
    write_layer_member(&dir, "git", "");
    let wrong = violations(2);
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].1, None);
    assert!(
        wrong[0]
            .2
            .as_ref()
            .unwrap()
            .contains("remove it from [allow]")
    );
    // An owned exception is the way past it.
    write_layer_member(&dir, "git", sideways);
    let exception = format!(
        "[[exception]]\nfrom = \"git\"\nto = \"format\"\nowner = {TEST_OWNER:?}\nexpires = 2099-01-01\n"
    );
    let strict = format!("{LAYER_POLICY}[rules]\nbelow_only = true\n{exception}");
    fs::write(&policy, &strict).unwrap();
    assert!(violations(0).is_empty());

    // front, alone at the top rank, depends on kernel.
    write_layer_member(&dir, "git", "");
    let top = |targets: &str| {
        fs::write(
            &policy,
            format!("{LAYER_POLICY}[rules]\ntop_targets = [{targets}]\n"),
        )
        .unwrap();
    };
    top("\"format\"");
    let wrong = violations(2);
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].0.as_deref(), Some("front -> kernel"));
    assert_eq!(wrong[0].1.as_deref(), Some("crates/front/Cargo.toml"));
    assert!(wrong[0].2.as_ref().unwrap().contains("top_targets"));
    top("\"kernel\", \"format\"");
    assert!(violations(0).is_empty());
    for wrong in [
        format!("{LAYER_POLICY}[rules]\ntop_targets = [\"nobody\"]\n"),
        format!("{LAYER_POLICY}[rules]\nbelow_only = \"yes\"\n"),
        format!("{LAYER_POLICY}[rules]\nsideways = true\n"),
    ] {
        fs::write(&policy, wrong).unwrap();
        let (code, report) = guard_with_metadata(&dir);
        assert_eq!(code, 1, "{report}");
        assert_eq!(report["diagnostics"][0]["code"], "guard.config_invalid");
    }

    // Loosening either rule is growth since the base.
    fs::write(
        &policy,
        format!("{LAYER_POLICY}[rules]\nbelow_only = true\ntop_targets = [\"kernel\"]\n"),
    )
    .unwrap();
    init_baseline(&dir);
    for (rules, grown) in [
        ("top_targets = [\"kernel\"]\n", vec!["rule below_only"]),
        (
            "below_only = true\ntop_targets = [\"kernel\", \"format\"]\n",
            vec!["rule top_targets format"],
        ),
        ("", vec!["rule below_only", "rule top_targets"]),
    ] {
        fs::write(&policy, format!("{LAYER_POLICY}[rules]\n{rules}")).unwrap();
        let (code, report) = guard_cmd(&dir, &["--base", "baseline"]);
        assert_eq!(code, 2, "{report}");
        let entries: Vec<_> = report["data"]["checks"][0]["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["entry"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(entries, grown, "{report}");
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn mdkg_guard_marks_layers_unmeasured_and_checks_supplied_metadata() {
    let dir = layer_workspace();
    let (code, report) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(
        report["data"]["checks"][0]["status"], "not_measured",
        "{report}"
    );
    let info = &report["diagnostics"][0];
    assert_eq!(info["code"], "guard.not_measured", "{report}");
    assert!(
        info["message"].to_string().contains("--cargo-metadata"),
        "{report}"
    );

    let (code, report) = guard_with_metadata(&dir);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["data"]["checks"][0]["status"], "passed", "{report}");

    let mut metadata: serde_json::Value =
        serde_json::from_slice(&cargo_metadata(&dir)).expect("Cargo metadata");
    metadata["workspace_root"] = serde_json::json!(dir.join("another-workspace"));
    fs::write(dir.join("wrong.json"), metadata.to_string()).expect("wrong workspace");
    let (code, report) = guard_cmd(&dir, &["--cargo-metadata", "wrong.json"]);
    assert_eq!(code, 1, "{report}");
    assert!(
        report["diagnostics"][0]["message"]
            .to_string()
            .contains("expected"),
        "{report}"
    );

    fs::write(dir.join("invalid.json"), "{").expect("invalid metadata");
    let (code, report) = guard_cmd(&dir, &["--cargo-metadata", "invalid.json"]);
    assert_eq!(code, 1, "{report}");
    assert_eq!(
        report["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{report}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// R5: a violation planted in a repository fails the guard's check, as
/// these tests run it, and `mdkg guard`, with the rule, the file and line
/// and the baseline entry; the exit codes are guard's documented ones.
#[test]
fn a_planted_violation_fails_the_check_and_mdkg_guard() {
    let dir = guarded();
    let spawns = |dir: &Path| guard::check(dir, Check::SpawnAllowlist, None).expect("a check");
    assert_eq!(spawns(&dir), Some(vec![]));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["violations"], 0, "{v}");
    let status: Vec<&str> = v["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .map(|c| c["status"].as_str().expect("a status"))
        .collect();
    assert_eq!(
        status,
        ["passed", "passed", "passed", "not_measured"],
        "{v}"
    );
    assert!(
        v["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["code"] == "guard.not_measured"),
        "{v}"
    );

    // A second site in the allowed function, and one in a new function.
    fs::write(
        dir.join("crates/x/src/a.rs"),
        "use std::process::Command;\nfn run() { Command::new(\"a\"); }\n\
         fn launch() { Command::new(\"b\"); }\nfn run2() {}\n",
    )
    .expect("planted");
    let wrong = spawns(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/a.rs"));
    assert_eq!(wrong[0].line, Some(3));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");
    let found = &v["data"]["checks"][0]["violations"][0];
    assert_eq!(found["rule"], "spawn-allowlist.toml", "{v}");
    assert_eq!(found["path"], "crates/x/src/a.rs", "{v}");
    assert_eq!(found["line"], 3, "{v}");
    let d = &v["diagnostics"][0];
    assert_eq!(d["code"], "guard.violation", "{v}");
    fs::write(
        dir.join("crates/x/src/a.rs"),
        "use std::process::Command;\nfn run() { Command::new(\"a\"); Command::new(\"b\"); }\n",
    )
    .expect("planted");
    let wrong = spawns(&dir).expect("violations");
    assert_eq!(wrong[0].entry.as_deref(), Some("run = 1"), "{wrong:?}");
    assert_eq!(wrong[0].line, Some(2), "{wrong:?}");

    // A measurement over its ceiling names the entry exceeded.
    let measured = dir.join("measured.json");
    fs::write(&measured, r#"{"list": 2}"#).expect("measured");
    let (code, v) = guard_cmd(&dir, &["--measured", "measured.json"]);
    assert_eq!(code, 2, "{v}");
    let budgets = &v["data"]["checks"][3];
    assert_eq!(budgets["status"], "failed", "{v}");
    assert_eq!(budgets["violations"][0]["entry"], "list = 0", "{v}");
    let over = guard::check(
        &dir,
        Check::GitSpawnBudgets,
        Some(&BTreeMap::from([("list".to_string(), 2)])),
    )
    .expect("a check")
    .expect("measured");
    assert_eq!(over.len(), 1, "{over:?}");

    // A baseline entry with no reason makes the baseline invalid: a
    // refusal (1) naming the baseline file, not a violation (2).
    fs::write(
        dir.join("guard/timer-allowlist.toml"),
        "[[site]]\nfile = \"crates/x/src/a.rs\"\nfunctions = { run = 1 }\npermanent = \"fixture\"\n",
    )
    .expect("no reason");
    let e = guard::check(&dir, Check::TimerAllowlist, None).expect_err("an invalid baseline");
    assert!(e.to_string().contains("needs a reason"), "{e}");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{v}");
    let d = &v["diagnostics"][0];
    assert_eq!(d["code"], "guard.config_invalid", "{v}");
    assert_eq!(d["path"], "guard/timer-allowlist.toml", "{v}");
    fs::write(dir.join("guard/timer-allowlist.toml"), "# empty\n").expect("timer list");
    fs::write(
        dir.join("crates/x/src/a.rs"),
        "use std::process::Command;\nfn run() { Command::new(\"a\"); }\n",
    )
    .expect("a.rs");

    // A check guard.toml doesn't enable refuses through `guard::check`, so
    // a test running it fails when `mdkg guard` would skip it.
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\"]\n",
    )
    .expect("one check");
    let e = guard::check(&dir, Check::TimerAllowlist, None).expect_err("not enabled");
    assert!(
        e.to_string().contains("doesn't enable `timer-allowlist`"),
        "{e}"
    );
    assert_eq!(spawns(&dir), Some(vec![]));

    // guard.toml is read at the repository's top: a guard.toml in a
    // folder below it isn't, from there or from deeper.
    fs::create_dir_all(dir.join(".git")).expect("a repository");
    fs::create_dir_all(dir.join("sub/deeper")).expect("a subfolder");
    fs::write(
        dir.join("sub/guard.toml"),
        "baselines = \"nowhere\"\nchecks = []\n",
    )
    .expect("a nested guard.toml");
    let (code, v) = guard_cmd(&dir.join("sub/deeper"), &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["checks"][0]["name"], "spawn-allowlist", "{v}");
    assert_eq!(
        v["data"]["checks"][0]["baseline"], "guard/spawn-allowlist.toml",
        "{v}"
    );

    // An unknown check refuses (1); no guard.toml refuses (3), naming it.
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"nope\"]\n",
    )
    .expect("bad guard.toml");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "guard.config_invalid", "{v}");
    fs::remove_file(dir.join("guard.toml")).expect("remove guard.toml");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "guard.config_missing", "{v}");
    let message = v["diagnostics"][0]["message"].as_str().expect("a message");
    assert!(message.contains("guard.toml"), "{v}");
    dir.cleanup();
}

/// The timer rule through the guard and `mdkg guard`: a new timer site
/// fails at its file and line; an entry marks at most one reconcile pass
/// per service; and a file guard.toml's `tests` globs match is
/// test code, not checked.
#[test]
fn the_timer_rule_holds_one_reconcile_pass_per_service_and_skips_test_paths() {
    let dir = guarded();
    let _cleanup = FixtureCleanup(&dir);
    let timers = |dir: &Path| guard::check(dir, Check::TimerAllowlist, None).expect("a check");
    let list = |dir: &Path, text: &str| {
        fs::write(dir.join("guard/timer-allowlist.toml"), text).expect("timer list")
    };
    let site = |file: &str, functions: &str, service: &str, reconcile: Option<&str>| {
        let mark = reconcile.map_or(String::new(), |f| format!("reconcile = \"{f}\"\n"));
        format!(
            "[[site]]\nfile = \"{file}\"\nfunctions = {{ {functions} }}\nreason = \"r\"\n\
             permanent = \"fixture\"\nservice = \"{service}\"\n{mark}\n"
        )
    };

    // R1: a timer site the baseline doesn't list fails at its file and line.
    fs::write(
        dir.join("crates/x/src/b.rs"),
        "fn tick() {}\nfn pass() { std::thread::sleep(d()); }\n",
    )
    .expect("b.rs");
    let wrong = timers(&dir).expect("measured");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/b.rs"));
    assert_eq!(wrong[0].line, Some(2), "{wrong:?}");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");

    // R2: one reconcile pass for the service passes; a second site marked
    // for the same service fails, naming the second; another service's
    // mark is its own.
    fs::write(
        dir.join("crates/x/src/c.rs"),
        "fn pass() { std::thread::sleep(d()); }\n",
    )
    .expect("c.rs");
    let one = site("crates/x/src/b.rs", "pass = 1", "svc", Some("pass"));
    list(
        &dir,
        &format!(
            "{one}{}",
            site("crates/x/src/c.rs", "pass = 1", "svc", None)
        ),
    );
    assert_eq!(timers(&dir), Some(vec![]));
    list(
        &dir,
        &format!(
            "{one}{}",
            site("crates/x/src/c.rs", "pass = 1", "svc", Some("pass"))
        ),
    );
    let wrong = timers(&dir).expect("measured");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/c.rs"));
    assert_eq!(wrong[0].entry.as_deref(), Some("reconcile = pass"));
    assert!(
        wrong[0].message.contains("svc's reconcile pass"),
        "{wrong:?}"
    );
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "guard.violation", "{v}");
    list(
        &dir,
        &format!(
            "{one}{}",
            site("crates/x/src/c.rs", "pass = 1", "other", Some("pass"))
        ),
    );
    assert_eq!(timers(&dir), Some(vec![]));

    // A mark naming a function the entry doesn't list, or one with more
    // than one site, makes the baseline invalid (1), as does a mark in
    // another check's baseline.
    list(
        &dir,
        &site("crates/x/src/b.rs", "pass = 1", "svc", Some("tick")),
    );
    let e = timers_err(&dir);
    assert!(e.contains("which its functions don't list"), "{e}");
    fs::write(
        dir.join("crates/x/src/b.rs"),
        "fn pass() { std::thread::sleep(d()); std::thread::sleep(d()); }\n",
    )
    .expect("b.rs");
    list(
        &dir,
        &site("crates/x/src/b.rs", "pass = 2", "svc", Some("pass")),
    );
    let e = timers_err(&dir);
    assert!(e.contains("is one timed wait"), "{e}");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{v}");
    list(&dir, &site("crates/x/src/b.rs", "pass = 2", "svc", None));
    fs::remove_file(dir.join("crates/x/src/c.rs")).expect("c.rs");
    fs::write(
        dir.join("guard/spawn-allowlist.toml"),
        site("crates/x/src/a.rs", "run = 1", "o", Some("run")),
    )
    .expect("spawn list");
    let e = guard::check(&dir, Check::SpawnAllowlist, None).expect_err("a misplaced mark");
    assert!(
        e.to_string().contains("only timer-allowlist.toml does"),
        "{e}"
    );
    fs::write(
        dir.join("guard/spawn-allowlist.toml"),
        site("crates/x/src/a.rs", "run = 1", "o", None),
    )
    .expect("spawn list");

    // R3: a file the `tests` globs match isn't checked; one they don't
    // match still is. A bad glob refuses guard.toml.
    fs::create_dir_all(dir.join("crates/x/src/support")).expect("support");
    fs::write(
        dir.join("crates/x/src/support/testutil.rs"),
        "fn wait() { std::thread::sleep(d()); }\n",
    )
    .expect("testutil.rs");
    let wrong = timers(&dir).expect("measured");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(
        wrong[0].path.as_deref(),
        Some("crates/x/src/support/testutil.rs")
    );
    let config = |tests: &str| {
        fs::write(
            dir.join("guard.toml"),
            format!(
                "baselines = \"guard\"\nchecks = [\"spawn-allowlist\", \"timer-allowlist\"]\n\
                 tests = [{tests}]\n"
            ),
        )
        .expect("guard.toml")
    };
    config("\"crates/*/src/**/testutil.rs\"");
    assert_eq!(timers(&dir), Some(vec![]));
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{v}");
    config("\"crates/*/src/other/**\"");
    assert_eq!(timers(&dir).expect("measured").len(), 1);
    config("\"/crates/**\"");
    let e = guard::check(&dir, Check::TimerAllowlist, None).expect_err("a bad glob");
    assert!(e.to_string().contains("`tests`"), "{e}");
    config("1");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "guard.config_invalid", "{v}");
}

/// The timer check's refusal on `dir`, as text.
fn timers_err(dir: &Path) -> String {
    guard::check(dir, Check::TimerAllowlist, None)
        .expect_err("an invalid baseline")
        .to_string()
}

#[test]
fn product_source_files_stay_within_the_file_size_limit() {
    let wrong = ratchet(Check::FileSize);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `n` lines of code, in a function, after a comment and before a test
/// module, neither of which counts.
fn code_of(n: usize) -> String {
    let body = "    let _ = 1;\n".repeat(n - 2);
    format!(
        "// a comment line\n/* and a block\n   comment */\nfn f() {{\n{body}}}\n\n\
         #[cfg(test)]\nmod tests {{\n    fn t() {{}}\n}}\n"
    )
}

fn oversized(file: &str, lines: usize) -> String {
    format!(
        "[[oversized]]\nfile = \"{file}\"\nlines = {lines}\nreason = \"r\"\n\
         owner = {TEST_OWNER:?}\nexpires = 2099-01-01\n"
    )
}

/// A guarded repository with only the file-size check, at `limit`.
fn sized(limit: usize, rows: &str) -> common::temp::Root {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"file-size\"]\n",
    )
    .expect("guard.toml");
    fs::write(
        dir.join("guard/file-size.toml"),
        format!("limit = {limit}\n{rows}"),
    )
    .expect("sizes");
    dir
}

/// G0C R2, the file-size check through the guard and `mdkg guard`: a new
/// file over the limit fails, counted in lines of code (comments and test
/// items don't count); a listed file passes up to its ceiling and fails
/// past it; an entry for a file back within the limit, or gone, fails; and
/// an entry needs an owner and an expiry.
#[test]
fn a_planted_oversized_file_fails_mdkg_guard() {
    let dir = sized(5, "");
    let sizes = |dir: &Path| guard::check(dir, Check::FileSize, None).expect("a check");
    let big = dir.join("crates/x/src/big.rs");
    fs::write(&big, code_of(5)).expect("at the limit");
    assert_eq!(sizes(&dir), Some(vec![]));
    assert_eq!(guard_cmd(&dir, &[]).0, 0);

    fs::write(&big, code_of(6)).expect("a planted oversized file");
    let wrong = sizes(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(wrong[0].path.as_deref(), Some("crates/x/src/big.rs"));
    assert!(wrong[0].message.contains("6 lines of code"), "{wrong:?}");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["data"]["checks"][0]["name"], "file-size", "{v}");
    assert_eq!(
        v["data"]["checks"][0]["violations"][0]["rule"], "file-size.toml",
        "{v}"
    );

    // Listed with a ceiling, it may hold up to it, and not past it.
    let baseline = dir.join("guard/file-size.toml");
    fs::write(
        &baseline,
        format!("limit = 5\n{}", oversized("crates/x/src/big.rs", 7)),
    )
    .expect("list it");
    assert_eq!(sizes(&dir), Some(vec![]));
    fs::write(&big, code_of(7)).expect("at its ceiling");
    assert_eq!(sizes(&dir), Some(vec![]));
    fs::write(&big, code_of(8)).expect("past its ceiling");
    let wrong = sizes(&dir).expect("violations");
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert_eq!(
        wrong[0].entry.as_deref(),
        Some("crates/x/src/big.rs = 7"),
        "{wrong:?}"
    );

    // Back within the limit, or gone, its entry fails.
    fs::write(&big, code_of(4)).expect("split");
    let wrong = sizes(&dir).expect("violations");
    assert!(wrong[0].message.contains("remove its entry"), "{wrong:?}");
    fs::remove_file(&big).expect("gone");
    let wrong = sizes(&dir).expect("violations");
    assert!(
        wrong[0].message.contains("isn't a source file"),
        "{wrong:?}"
    );

    // An entry without ownership, or not over the limit, refuses the file.
    for (rows, says) in [
        (
            "[[oversized]]\nfile = \"crates/x/src/big.rs\"\nlines = 7\nreason = \"r\"\n".to_owned(),
            "owner",
        ),
        (oversized("crates/x/src/big.rs", 5), "within the limit"),
        (
            oversized("crates/x/src/big.rs", 7).repeat(2),
            "listed twice",
        ),
    ] {
        fs::write(&baseline, format!("limit = 5\n{rows}")).expect("bad entry");
        let (code, v) = guard_cmd(&dir, &[]);
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["diagnostics"][0]["code"], "guard.config_invalid", "{v}");
        assert!(
            v["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(says),
            "{v}"
        );
    }
    fs::write(&baseline, "# no limit\n").expect("no limit");
    assert_eq!(guard_cmd(&dir, &[]).0, 1);
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// G0C R2 with `--base`: enabling the check with its starting list grows
/// nothing; a listed file may not grow against the base, though it stays
/// under its ceiling, unless HEAD has a DECISION: line; a raised ceiling,
/// a raised limit and a new entry are growth; a file-only move isn't.
#[test]
fn guard_base_ref_refuses_growth_of_an_oversized_file() {
    let dir = guarded();
    let big = dir.join("crates/x/src/big.rs");
    fs::write(&big, code_of(7)).expect("an oversized file");
    init_baseline(&dir);
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"spawn-allowlist\", \"timer-allowlist\", \
         \"cli-op-modules\", \"git-spawn-budgets\", \"file-size\"]\n",
    )
    .expect("enable file-size");
    let baseline = dir.join("guard/file-size.toml");
    let listed = format!("limit = 5\n{}", oversized("crates/x/src/big.rs", 9));
    fs::write(&baseline, &listed).expect("its starting list");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 0, "{v}");
    baseline_git(&dir, &["add", "."]);
    baseline_git(&dir, &["commit", "-m", "Enable file-size"]);

    let file_size = |v: &serde_json::Value| {
        v["data"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "file-size")
            .unwrap()["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["message"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    fs::write(&big, code_of(8)).expect("grow under its ceiling");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "the ceiling alone allows it: {v}");
    let (code, v) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 2, "{v}");
    let wrong = file_size(&v);
    assert_eq!(wrong.len(), 1, "{v}");
    assert!(wrong[0].contains("grows from 7 to 8 lines of code"), "{v}");
    fs::write(&big, code_of(6)).expect("shrink");
    assert_eq!(guard_cmd(&dir, &["--base", "HEAD"]).0, 0);

    for (rows, entry) in [
        (
            format!("limit = 5\n{}", oversized("crates/x/src/big.rs", 10)),
            "crates/x/src/big.rs = 10",
        ),
        (
            format!("limit = 6\n{}", oversized("crates/x/src/big.rs", 9)),
            "limit = 6",
        ),
    ] {
        fs::write(&baseline, rows).expect("grow the baseline");
        let (code, v) = guard_cmd(&dir, &["--base", "HEAD"]);
        assert_eq!(code, 2, "{v}");
        assert!(
            file_size(&v).iter().any(|m| m.starts_with(entry)),
            "{entry}: {v}"
        );
    }

    // A file-only move: the row follows the file.
    fs::rename(&big, dir.join("crates/x/src/moved.rs")).expect("move");
    fs::write(
        &baseline,
        format!("limit = 5\n{}", oversized("crates/x/src/moved.rs", 9)),
    )
    .expect("move its row");
    let (code, v) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 0, "{v}");
    // A second oversized file is a new entry.
    fs::write(dir.join("crates/x/src/other.rs"), code_of(6)).expect("another");
    fs::write(
        &baseline,
        format!(
            "limit = 5\n{}{}",
            oversized("crates/x/src/moved.rs", 9),
            oversized("crates/x/src/other.rs", 6)
        ),
    )
    .expect("list it");
    let (code, v) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 2, "{v}");
    assert!(
        file_size(&v)[0].starts_with("crates/x/src/other.rs = 6"),
        "{v}"
    );
    baseline_git(&dir, &["add", "."]);
    baseline_git(
        &dir,
        &[
            "commit",
            "-m",
            "Approved",
            "-m",
            "DECISION: fixture approval",
        ],
    );
    fs::write(dir.join("crates/x/src/other.rs"), code_of(6)).expect("unchanged");
    let (code, v) = guard_cmd(&dir, &["--base", "HEAD~1"]);
    assert_eq!(code, 0, "{v}");
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// One clippy JSON message for `lint` at `file`:`line`.
fn clippy_message(lint: &str, file: &str, line: usize) -> String {
    serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "code": {"code": lint},
            "level": "warning",
            "spans": [
                {"file_name": file, "line_start": line, "column_start": 1, "is_primary": true},
                {"file_name": file, "line_start": line + 9, "column_start": 1, "is_primary": false}
            ]
        }
    })
    .to_string()
}

/// G0C R1, the clippy-lints check, report-only: without `--clippy` only
/// its baseline is read; with it, each listed lint's warnings are counted
/// once per primary span (a file built for two targets repeats them),
/// other lints are left out, and the counts are reported in JSON and text
/// without ever failing. Output from a failed or unfinished build
/// refuses, and so does a baseline holding anything but lint names.
#[test]
fn mdkg_guard_reports_clippy_lint_counts_from_supplied_messages() {
    let dir = guarded();
    fs::write(
        dir.join("guard.toml"),
        "baselines = \"guard\"\nchecks = [\"clippy-lints\"]\n",
    )
    .expect("guard.toml");
    let baseline = dir.join("guard/clippy-lints.toml");
    let lints =
        "lints = [\"clippy::too_many_lines\", \"clippy::allow_attributes_without_reason\"]\n";
    fs::write(&baseline, lints).expect("lints");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["checks"][0]["status"], "not_measured", "{v}");
    assert!(v["data"]["checks"][0].get("counts").is_none(), "{v}");

    let finished = r#"{"reason":"build-finished","success":true}"#;
    let long = clippy_message("clippy::too_many_lines", "crates/x/src/a.rs", 3);
    let other = clippy_message("clippy::needless_return", "crates/x/src/a.rs", 4);
    let messages = dir.join("clippy.json");
    let write = |lines: &[&str]| {
        fs::write(&messages, lines.join("\n") + "\n").expect("clippy messages");
    };
    // Twice for the lib and test targets, and another lint: one warning.
    write(&[&long, &long, &other, &other, finished]);
    let (code, v) = guard_cmd(&dir, &["--clippy", "clippy.json"]);
    assert_eq!(code, 0, "{v}");
    let check = &v["data"]["checks"][0];
    assert_eq!(check["status"], "passed", "{v}");
    assert_eq!(
        check["counts"],
        serde_json::json!({"clippy::allow_attributes_without_reason": 0, "clippy::too_many_lines": 1}),
        "{v}"
    );

    // More warnings are reported, never failed on.
    let lines: Vec<String> = (0..200)
        .map(|n| clippy_message("clippy::too_many_lines", "crates/x/src/a.rs", 10 * n + 3))
        .collect();
    let mut many: Vec<&str> = lines.iter().map(String::as_str).collect();
    many.push(finished);
    write(&many);
    let (code, v) = guard_cmd(&dir, &["--clippy", "clippy.json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        v["data"]["checks"][0]["counts"]["clippy::too_many_lines"], 200,
        "{v}"
    );
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .current_dir(&dir)
        .args(["guard", "--clippy", "clippy.json"])
        .env("HOME", &dir)
        .output()
        .expect("run mdkg guard");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("  clippy::too_many_lines: 200\n"), "{text}");

    for lines in [
        vec![long.as_str()],
        vec![
            long.as_str(),
            r#"{"reason":"build-finished","success":false}"#,
        ],
        vec!["not json", finished],
    ] {
        write(&lines);
        let (code, v) = guard_cmd(&dir, &["--clippy", "clippy.json"]);
        assert_eq!(code, 1, "{lines:?}: {v}");
        assert_eq!(
            v["diagnostics"][0]["code"], "usage.invalid_arguments",
            "{v}"
        );
    }

    // A ceiling is an allowance this check doesn't take.
    for wrong in [
        format!("{lints}[[lint]]\nname = \"clippy::too_many_lines\"\nceiling = 1\n"),
        "lints = [\"clippy::x\", \"clippy::x\"]\n".to_owned(),
        "lints = 1\n".to_owned(),
    ] {
        fs::write(&baseline, wrong).expect("bad baseline");
        let (code, v) = guard_cmd(&dir, &[]);
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["diagnostics"][0]["code"], "guard.config_invalid", "{v}");
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// G0C V1 F1: a check the base knows but doesn't enable compares against
/// an empty baseline, so re-enabling it with rows needs a DECISION: line;
/// only a check added after G0B, in a base with no baseline file for it,
/// starts free.
#[test]
fn guard_base_ref_ratchets_a_reenabled_check_from_empty() {
    let dir = guarded();
    let config = dir.join("guard.toml");
    let enabled = fs::read_to_string(&config).expect("guard.toml");
    let disabled = enabled.replace(", \"git-spawn-budgets\"]", "]");
    assert_ne!(enabled, disabled);
    fs::write(&config, &disabled).expect("disable budgets at the base");
    let sizes = dir.join("guard/file-size.toml");
    fs::write(&sizes, "limit = 5\n").expect("a known, disabled file-size");
    init_baseline(&dir);

    fs::write(
        &config,
        enabled.replace(
            "\"git-spawn-budgets\"]",
            "\"git-spawn-budgets\", \"file-size\", \"clippy-lints\"]",
        ),
    )
    .expect("re-enable them");
    fs::write(
        dir.join("guard/clippy-lints.toml"),
        "lints = [\"clippy::x\"]\n",
    )
    .expect("lints");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{v}");
    let entries: Vec<(String, String)> = v["data"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| {
            c["violations"].as_array().unwrap().iter().map(|w| {
                (
                    c["name"].as_str().unwrap().to_owned(),
                    w["entry"].as_str().unwrap_or_default().to_owned(),
                )
            })
        })
        .collect();
    assert_eq!(
        entries,
        [
            ("git-spawn-budgets".to_owned(), "list = 0".to_owned()),
            ("file-size".to_owned(), "limit = 5".to_owned()),
        ],
        "{v}"
    );
    // With no file-size baseline at the base, the new check starts free.
    baseline_git(&dir, &["rm", "-q", "--cached", "guard/file-size.toml"]);
    baseline_git(&dir, &["commit", "-q", "-m", "No file-size baseline"]);
    let (code, v) = guard_cmd(&dir, &["--base", "HEAD"]);
    assert_eq!(code, 2, "budgets still grow: {v}");
    assert_eq!(v["data"]["violations"], 1, "{v}");
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// G0C V1 F3: a row pointed from a deleted oversized file at an unrelated
/// new one isn't a move: the new file is held to the limit. A rename git
/// would see keeps the row and is held to the old file's size.
#[test]
fn guard_base_ref_holds_an_unrelated_new_file_to_the_limit() {
    let dir = sized(5, &oversized("crates/x/src/big.rs", 9));
    let big = dir.join("crates/x/src/big.rs");
    fs::write(&big, code_of(7)).expect("an oversized file");
    init_baseline(&dir);

    fs::remove_file(&big).expect("delete it");
    let other = dir.join("crates/x/src/other.rs");
    let unrelated: String = (0..7).map(|n| format!("const C{n}: u8 = {n};\n")).collect();
    fs::write(&other, unrelated).expect("an unrelated oversized file");
    fs::write(
        dir.join("guard/file-size.toml"),
        format!("limit = 5\n{}", oversized("crates/x/src/other.rs", 9)),
    )
    .expect("point the row at it");
    let (code, v) = guard_cmd(&dir, &[]);
    assert_eq!(code, 0, "its ceiling alone allows it: {v}");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{v}");
    let found = &v["data"]["checks"][0]["violations"];
    assert_eq!(found.as_array().unwrap().len(), 1, "{v}");
    assert!(
        found[0]["message"]
            .as_str()
            .unwrap()
            .contains("renames no file"),
        "{v}"
    );

    // A rename, edited a little, keeps the row and the old size.
    fs::write(&other, code_of(7).replace("fn f()", "fn g()")).expect("a rename");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 0, "{v}");
    fs::write(&other, code_of(8)).expect("a rename that grows");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{v}");
    assert!(
        v["data"]["checks"][0]["violations"][0]["message"]
            .as_str()
            .unwrap()
            .contains("(crates/x/src/big.rs there)"),
        "{v}"
    );
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// G0C V1 F4: build scripts, examples and benches are measured too.
#[test]
fn a_planted_oversized_build_script_or_example_fails_mdkg_guard() {
    let dir = sized(5, "");
    for rel in [
        "crates/x/build.rs",
        "crates/x/examples/demo.rs",
        "crates/x/benches/b.rs",
    ] {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).expect("folder");
        fs::write(&path, code_of(6)).expect("planted");
        let (code, v) = guard_cmd(&dir, &[]);
        assert_eq!(code, 2, "{rel}: {v}");
        assert_eq!(v["data"]["checks"][0]["violations"][0]["path"], rel, "{v}");
        fs::write(&path, code_of(5)).expect("within the limit");
        assert_eq!(guard_cmd(&dir, &[]).0, 0, "{rel}");
    }
    fs::remove_dir_all(dir).expect("remove fixture");
}

/// G0C V2 F3: rename detection compares lines of code only, so an
/// unrelated file sharing a listed file's comments (or strings or tests)
/// doesn't inherit its row.
#[test]
fn guard_base_ref_sees_no_rename_in_shared_comments_alone() {
    let dir = sized(5, &oversized("crates/x/src/big.rs", 9));
    let notes: String = (0..20).map(|n| format!("// shared note {n}\n")).collect();
    let tests = "#[cfg(test)]\nmod tests {\n    fn t() { let _ = \"same\"; }\n}\n";
    let big = dir.join("crates/x/src/big.rs");
    fs::write(&big, format!("{notes}{}{tests}", code_of(7))).expect("an oversized file");
    init_baseline(&dir);

    fs::remove_file(&big).expect("delete it");
    let other = dir.join("crates/x/src/other.rs");
    let unrelated: String = (0..7).map(|n| format!("const C{n}: u8 = {n};\n")).collect();
    fs::write(&other, format!("{notes}{unrelated}{tests}")).expect("comments and tests shared");
    fs::write(
        dir.join("guard/file-size.toml"),
        format!("limit = 5\n{}", oversized("crates/x/src/other.rs", 9)),
    )
    .expect("point the row at it");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 2, "{v}");
    let found = v["data"]["checks"][0]["violations"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{v}");
    assert!(
        found[0]["message"]
            .as_str()
            .unwrap()
            .contains("renames no file"),
        "{v}"
    );

    // The same comments around the moved code is still a rename.
    fs::write(&other, format!("{notes}{}{tests}", code_of(7))).expect("a rename");
    let (code, v) = guard_cmd(&dir, &["--base", "baseline"]);
    assert_eq!(code, 0, "{v}");
    fs::remove_dir_all(dir).expect("remove fixture");
}
