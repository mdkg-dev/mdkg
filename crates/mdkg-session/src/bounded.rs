//! A command's output within a time and size limit, and stopping a
//! command with everything it started: the launcher's git and harness
//! runs, and the tools found in the system's own folders.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const STDERR_CAPTURE_LIMIT: u64 = 1 << 16;

/// A command's output, given up on after `limit`: the launcher holds the
/// turn lease while it waits, and git or Codex can block on a FIFO a worker
/// planted. Both pipes are drained while it runs; only the first `max`
/// bytes of stdout are kept, and the command is stopped as soon as it
/// passes them. A timeout stops it and everything it started, gently first
/// (git then clears its lock files), and output is awaited only until the
/// deadline, whoever still holds the pipes. `input`, when given, is written
/// to its stdin.
pub fn run_bounded(
    command: &mut Command,
    input: Option<&[u8]>,
    max: u64,
    limit: Duration,
) -> std::io::Result<std::process::Output> {
    collect_bounded_output(max, limit, || {
        // Tracked, so a SIGTERM or SIGINT to mdkg reaches it and what it starts
        // (a `git worktree add` an install runs, say) before mdkg exits.
        let child = mdkg_git::children::spawn(
            command
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;
        let (stdin, out, err) = {
            let mut c = child.child();
            (c.stdin.take(), c.stdout.take(), c.stderr.take())
        };
        if let (Some(data), Some(mut stdin)) = (input, stdin) {
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
        }
        let out = out.map(|r| Box::new(r) as OutputPipe);
        let err = err.map(|r| Box::new(r) as OutputPipe);
        Ok((child, out, err))
    })
}

type OutputPipe = Box<dyn std::io::Read + Send>;
type ChildPipes = (
    mdkg_git::children::Tracked,
    Option<OutputPipe>,
    Option<OutputPipe>,
);

fn read_output_pipe(
    mut r: impl std::io::Read,
    keep: u64,
    flag: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    (&mut r).take(keep).read_to_end(&mut buf)?;
    if buf.len() as u64 == keep
        && let Some(flag) = flag
    {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    std::io::copy(&mut r, &mut std::io::sink())?;
    Ok(buf)
}

// The pipe inputs are separate from the child so read faults can be injected
// deterministically without process-wide environment or filesystem tricks.
fn collect_bounded_output(
    max: u64,
    limit: Duration,
    start: impl FnOnce() -> std::io::Result<ChildPipes>,
) -> std::io::Result<std::process::Output> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::RecvTimeoutError;

    let deadline = Instant::now().checked_add(limit).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "command timeout overflows its deadline",
        )
    })?;
    let (child, out, err) = start()?;
    let over = std::sync::Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<(usize, std::io::Result<Vec<u8>>)>();
    let drain = |r: Option<OutputPipe>,
                 slot: usize,
                 keep: u64,
                 flag: Option<std::sync::Arc<AtomicBool>>| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let result = r.map_or_else(
                || Ok(Vec::new()),
                |r| read_output_pipe(r, keep, flag.as_deref()),
            );
            let _ = tx.send((slot, result));
        });
    };
    drain(out, 0, max.saturating_add(1), Some(over.clone()));
    drain(err, 1, STDERR_CAPTURE_LIMIT, None);
    // Keep the channel connected while polling a child that has already
    // closed both pipes. Once it exits, only its pipe readers matter.
    let mut child_running = Some(tx);
    let too_large = || std::io::Error::other("its output was too large");
    let late = || std::io::Error::new(std::io::ErrorKind::TimedOut, "it didn't finish in time");
    let mut exited = None;
    let mut got: [Option<Vec<u8>>; 2] = [None, None];
    let mut pipe_error = None;
    let status = loop {
        if exited.is_none() {
            if over.load(Ordering::SeqCst) {
                stop(&mut child.child());
                return Err(too_large());
            }
            exited = child.child().try_wait()?;
            if exited.is_some() {
                drop(child_running.take());
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let wait = if let Some(status) = exited {
            if let Some(error) = pipe_error.take() {
                return Err(error);
            }
            if got.iter().all(Option::is_some) {
                break status;
            }
            // recv_timeout builds its own deadline. Use short waits even
            // when the caller's deadline is near Instant's upper limit.
            left.clamp(Duration::from_millis(50), Duration::from_secs(60))
        } else {
            if left.is_zero() {
                stop(&mut child.child());
                return Err(late());
            }
            left.min(Duration::from_millis(10))
        };
        match rx.recv_timeout(wait) {
            Ok((slot, Ok(buf))) => got[slot] = Some(buf),
            Ok((_, Err(error))) => {
                pipe_error.get_or_insert(error);
            }
            Err(RecvTimeoutError::Timeout) if exited.is_none() || wait < left => {}
            Err(_) => return Err(late()),
        }
    };
    let [stdout, stderr] = got.map(Option::unwrap_or_default);
    if stdout.len() as u64 > max {
        return Err(too_large());
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// [`run_bounded`] with nothing on stdin.
pub fn capped_output(
    command: &mut Command,
    max: u64,
    limit: Duration,
) -> std::io::Result<std::process::Output> {
    run_bounded(command, None, max, limit)
}

/// [`capped_output`] with no size cap.
pub fn output_within(
    command: &mut Command,
    limit: Duration,
) -> std::io::Result<std::process::Output> {
    capped_output(command, u64::MAX - 1, limit)
}

/// A system tool by absolute path, never from the PATH an agent's folder
/// could shadow (review of 7e6f4b7).
pub fn system_tool(name: &str) -> PathBuf {
    find_system_tool(name).unwrap_or_else(|| PathBuf::from("/bin").join(name))
}

/// A system tool in the system's own folders, NixOS's included, if any.
pub fn find_system_tool(name: &str) -> Option<PathBuf> {
    [
        "/bin",
        "/usr/bin",
        "/usr/sbin",
        "/sbin",
        "/run/current-system/sw/bin",
    ]
    .iter()
    .map(|d| Path::new(d).join(name))
    .find(|p| p.is_file())
}

/// Every process's (pid, ppid), read in place (no `ps`); empty when the
/// table can't be read.
fn process_table() -> Vec<(u32, u32)> {
    crate::seam::classify::Table::read()
        .map(|t| t.rows().map(|(pid, p)| (pid, p.parent)).collect())
        .unwrap_or_default()
}

/// Every process under `root`, deepest first.
pub fn descendants(root: u32) -> Vec<u32> {
    let pairs = process_table();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in &pairs {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found.reverse();
    found
}

pub fn signal(pids: &[u32], sig: &str) {
    if pids.is_empty() {
        return;
    }
    let ids: Vec<String> = pids.iter().map(u32::to_string).collect();
    mdkg_git::children::note_spawn();
    let _ = Command::new(system_tool("kill"))
        .arg(sig)
        .args(&ids)
        .stderr(Stdio::null())
        .status();
}

/// Stops a command and everything it started (a build, a server); its
/// descendants are found in the process table.
fn stop(child: &mut Child) {
    let mut pids = descendants(child.id());
    pids.push(child.id());
    signal(&pids, "-TERM");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signal(&pids, "-KILL");
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    struct FaultAfterPrefix {
        prefix: std::io::Cursor<Vec<u8>>,
        failed: bool,
        tail: std::io::Cursor<Vec<u8>>,
    }

    impl std::io::Read for FaultAfterPrefix {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.prefix.position() < self.prefix.get_ref().len() as u64 {
                return self.prefix.read(buf);
            }
            if !std::mem::replace(&mut self.failed, true) {
                return Err(std::io::Error::other("injected pipe read failure"));
            }
            self.tail.read(buf)
        }
    }

    fn fault_after_frame(size: usize) -> FaultAfterPrefix {
        let mut prefix = format!(
            "{}\0:000000 100644 {} {} A\0",
            "a".repeat(40),
            "0".repeat(40),
            "b".repeat(40)
        )
        .into_bytes();
        assert!(prefix.len() + 2 <= size);
        prefix.resize(size - 1, b'p');
        prefix.push(0);
        FaultAfterPrefix {
            prefix: std::io::Cursor::new(prefix),
            failed: false,
            // Old capture code discarded this after ignoring the error.
            tail: std::io::Cursor::new(b"more changes\0".to_vec()),
        }
    }

    #[test]
    fn bounded_pipe_errors_never_accept_valid_framed_prefixes() {
        // Both pipe slots fail during capture; stderr also fails while draining
        // after its retained prefix. Exercise the same channel assembly as the
        // actual child path, including a successful exit status.
        for (slot, size) in [(0, 200), (1, 200), (1, STDERR_CAPTURE_LIMIT as usize)] {
            let child = mdkg_git::children::spawn(
                sh("exit 0")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            )
            .expect("fixture child");
            let mut pipes: [Option<OutputPipe>; 2] = [None, None];
            pipes[slot] = Some(Box::new(fault_after_frame(size)));
            let [out, err] = pipes;
            let error =
                collect_bounded_output(1024, Duration::from_secs(60), || Ok((child, out, err)))
                    .expect_err("a partial stream must not become Output");
            assert_eq!(error.to_string(), "injected pipe read failure");
        }
    }

    #[test]
    fn output_pipe_capture_and_drain_errors_are_preserved() {
        for keep in [200, 201] {
            let error = read_output_pipe(fault_after_frame(200), keep, None)
                .expect_err("capture and drain both propagate errors");
            assert_eq!(error.to_string(), "injected pipe read failure");
        }
    }

    #[test]
    fn an_overflowing_deadline_is_refused_before_start() {
        let error = collect_bounded_output(100, Duration::MAX, || panic!("child started"))
            .expect_err("overflowing command timeout");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("overflows its deadline"));
    }

    #[test]
    fn output_over_the_cap_is_stopped_at_once() {
        let started = Instant::now();
        let e = capped_output(&mut sh("yes"), 10, Duration::from_secs(20)).expect_err("cap");
        assert!(e.to_string().contains("too large"), "{e}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_grandchild_holding_the_pipe_doesnt_outlast_the_limit() {
        let started = Instant::now();
        let r = capped_output(&mut sh("sleep 5 & echo hi"), 100, Duration::from_secs(1));
        assert!(r.is_err(), "{r:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_slow_command_times_out_and_input_reaches_stdin() {
        let e =
            capped_output(&mut sh("sleep 5"), 100, Duration::from_millis(300)).expect_err("slow");
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        let out =
            run_bounded(&mut sh("cat"), Some(b"piped"), 100, Duration::from_secs(5)).expect("cat");
        assert_eq!(out.stdout, b"piped");
    }
}
