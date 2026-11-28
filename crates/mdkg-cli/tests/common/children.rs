//! Every child a process starts, read from the OS, whatever starts it and
//! by whatever path: the idle acceptance tests' child count (GIDLE F1).
//!
//! A [`Children`] reading holds two numbers. The first is the reaped
//! children's total, which grows with every child the process has waited
//! for: their summed elapsed time on macOS (libproc's
//! `ri_child_elapsed_abstime`), their minor faults on Linux (`cminflt` in
//! `/proc/<pid>/stat`). Any child that ran adds to it. The second is the
//! children alive now, zombies included, so a child not yet reaped is
//! seen too. Between two readings, no new child means the same total and
//! no live child in either reading.

/// One reading of `pid`'s children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Children {
    /// What every reaped child adds to; never smaller later.
    pub reaped: u64,
    /// The children alive now.
    pub live: Vec<u32>,
}

/// Fails unless this machine's count sees a child that ran and was
/// reaped, and one still alive: the receipts run it before their window,
/// so a count that can't see children never passes one.
pub fn assert_counted() {
    let me = std::process::id();
    let before = of(me);
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .status()
        .expect("sh");
    assert!(status.success());
    let after = of(me);
    assert!(
        after.reaped > before.reaped,
        "a reaped child unseen: {before:?} {after:?}"
    );
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("sleep");
    let live = of(me).live;
    sleeper.kill().ok();
    sleeper.wait().ok();
    assert!(
        live.contains(&sleeper.id()),
        "a live child unseen: {live:?}"
    );
}

/// `pid`'s children now.
pub fn of(pid: u32) -> Children {
    Children {
        reaped: reaped(pid),
        live: live(pid),
    }
}

#[cfg(target_os = "macos")]
fn reaped(pid: u32) -> u64 {
    use libproc::libproc::pid_rusage::{RUsageInfoV2, pidrusage};
    let usage = pidrusage::<RUsageInfoV2>(i32::try_from(pid).expect("pid")).expect("rusage");
    usage.ri_child_elapsed_abstime
}

#[cfg(target_os = "macos")]
fn live(pid: u32) -> Vec<u32> {
    // `ps`, zombies included: libproc's parent filter can't tell no child
    // from an error (it reads a stale errno when the list is empty).
    let out = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .expect("ps");
    assert!(out.status.success(), "ps: {out:?}");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(|f| f.parse::<u32>().ok());
            let (child, parent) = (fields.next()??, fields.next()??);
            (parent == pid).then_some(child)
        })
        .collect()
}

/// Linux: the waited-for children's minor faults. Any child that execs
/// takes them, so the only children it can miss are a vfork child that
/// exits without exec and a child reaped automatically because SIGCHLD
/// is ignored. mdkg does neither: it starts children through std's
/// `Command` (which always execs) and sets no SIGCHLD disposition
/// (`git grep SIGCHLD -- crates/*/src` finds none). mdkg's spawn tally
/// and the receipts' git shim back it up.
#[cfg(target_os = "linux")]
fn reaped(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("stat");
    // After the command's `)`: state, ppid, pgrp, session, tty_nr, tpgid,
    // flags, minflt, then cminflt.
    let after = &stat[stat.rfind(')').expect("comm") + 1..];
    after
        .split_whitespace()
        .nth(8)
        .and_then(|f| f.parse().ok())
        .expect("cminflt")
}

#[cfg(target_os = "linux")]
fn live(pid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).expect("tasks") {
        let dir = task.expect("task").path();
        // Never taken for no child: a kernel without CONFIG_PROC_CHILDREN,
        // or a file that can't be read, fails the test. Only a thread that
        // ended since the listing is passed over.
        let text = match std::fs::read_to_string(dir.join("children")) {
            Ok(text) => text,
            Err(_) if !dir.exists() => continue,
            Err(e) => panic!("{}'s children can't be read: {e}", dir.display()),
        };
        pids.extend(
            text.split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok()),
        );
    }
    pids
}
