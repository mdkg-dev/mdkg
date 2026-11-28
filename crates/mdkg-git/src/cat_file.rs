use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::{
    EMPTY_TREE_SHA256, ObjectInfo, checkout_for, children, command, failure, signal_group,
    time_limit,
};

/// One long-lived `git cat-file --batch-command` for a worktree's
/// objects, so a command's object and tree reads share one process
/// instead of starting one each (decided 2026-10-31). An object can't
/// change, so nothing it reads goes stale; its worktree is found through
/// [`command`], the read cache, so a caller that writes checks again
/// before writing ([`super::ready_to_write`]).
///
/// Each request is bounded by the same time limit as any git command:
/// past it, git's whole group is killed, and the reader refuses every
/// later request, as it does after any error that could leave its stream
/// out of step. An object is named with no newline or NUL, so a name read
/// from a tree can be refused: walk trees by each entry's OID. Writing a
/// request isn't under the limit, but a request is one short line, sent
/// only once the last one is answered, to a git whose output is always
/// drained. Dropping the reader kills its git; a long-running loop must
/// drop its readers each turn or request, when it calls [`super::fresh_reads`].
#[derive(Debug)]
pub(super) struct CatFile {
    input: Input,
    pub(super) chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    pub(super) buf: Vec<u8>,
    pub(super) limit: Duration,
    pub(super) deadline: Instant,
    pub(super) oid_bytes: usize,
    pub(super) broken: bool,
}

#[derive(Debug)]
enum Input {
    Process {
        child: children::Tracked,
        stdin: Option<std::process::ChildStdin>,
    },
    #[cfg(test)]
    Recorded(Box<Command>),
}

impl CatFile {
    /// Starts the reader for the worktree `dir` is in.
    pub(super) fn open(dir: &Path) -> io::Result<Self> {
        let oid_bytes = match checkout_for(dir)?.empty_tree {
            EMPTY_TREE_SHA256 => 32,
            _ => 20,
        };
        let git = command(dir).args(["cat-file", "--batch-command"]);
        if let Some(refused) = git.refused {
            return Err(refused);
        }
        Self::spawned(git.command, oid_bytes, time_limit())
    }

    pub(super) fn spawned(
        mut command: Command,
        oid_bytes: usize,
        limit: Duration,
    ) -> io::Result<Self> {
        #[cfg(test)]
        if children::git_fixture_active() {
            children::count_start(children::Kind::Git, false);
            let (_, chunks) = mpsc::channel();
            return Ok(Self {
                input: Input::Recorded(Box::new(command)),
                chunks,
                buf: Vec::new(),
                limit,
                deadline: Instant::now(),
                oid_bytes,
                broken: false,
            });
        }
        let child = children::spawn(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        let (stdin, stdout) = {
            let mut child = child.child();
            (child.stdin.take(), child.stdout.take())
        };
        let Some(mut stdout) = stdout else {
            return Err(failure("cat-file has no output"));
        };
        // Bounded, so an object refused for its size buffers at most a
        // few chunks before git is killed; git waits while it's full.
        let (send, chunks) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            let mut chunk = vec![0; 64 * 1024];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if send.send(Ok(chunk[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        send.send(Err(e)).ok();
                        break;
                    }
                }
            }
        });
        Ok(Self {
            input: Input::Process { child, stdin },
            chunks,
            buf: Vec::new(),
            limit,
            deadline: Instant::now(),
            oid_bytes,
            broken: false,
        })
    }

    /// An object's identity, or `None` if there's no such object.
    pub(super) fn info(&mut self, object: &str) -> io::Result<Option<ObjectInfo>> {
        self.request("info", object, |_, info| Ok(info))
    }

    /// An object's identity and contents, or `None` if there's no such
    /// object. One larger than `cap` bytes is an error.
    pub(super) fn contents(
        &mut self,
        object: &str,
        cap: u64,
    ) -> io::Result<Option<(ObjectInfo, Vec<u8>)>> {
        self.request("contents", object, |reader, info| {
            if info.size > cap {
                return Err(failure(format!(
                    "object {} is {} bytes, over the {cap} allowed",
                    info.oid, info.size
                )));
            }
            let size = usize::try_from(info.size).map_err(|_| failure("object too large"))?;
            let data = reader.take(size)?;
            if reader.take(1)? != b"\n" {
                return Err(failure("cat-file's output is out of step"));
            }
            Ok((info, data))
        })
    }

    pub(super) fn answer<T>(
        &mut self,
        verb: &str,
        object: &str,
        body: impl FnOnce(&mut Self, ObjectInfo) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let request = format!("{verb} {object}\n");
        match &mut self.input {
            Input::Process { stdin, .. } => {
                let stdin = stdin
                    .as_mut()
                    .ok_or_else(|| failure("cat-file has no input"))?;
                stdin.write_all(request.as_bytes())?;
                stdin.flush()?;
            }
            #[cfg(test)]
            Input::Recorded(command) => {
                let output = children::git_fixture_output(command, Some(request.as_bytes()))
                    .expect("installed Git fixture")?;
                if !output.status.success() {
                    return Err(failure("recorded cat-file failed"));
                }
                self.buf.extend_from_slice(&output.stdout);
            }
        }
        let header = self.line()?;
        let header =
            String::from_utf8(header).map_err(|_| failure("unreadable cat-file header"))?;
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            return Ok(None);
        }
        let fields: Vec<&str> = header.split(' ').collect();
        let [oid, kind, size] = fields[..] else {
            return Err(failure("unexpected cat-file header"));
        };
        let info = ObjectInfo {
            oid: oid.to_string(),
            kind: kind.to_string(),
            size: size
                .parse()
                .map_err(|_| failure("unreadable object size"))?,
        };
        body(self, info).map(Some)
    }

    /// The next line, without its newline.
    fn line(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if let Some(at) = self.buf.iter().position(|&b| b == b'\n') {
                let line = self.buf[..at].to_vec();
                self.buf.drain(..=at);
                return Ok(line);
            }
            self.fill()?;
        }
    }

    /// The next `n` bytes.
    fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() < n {
            self.fill()?;
        }
        Ok(self.buf.drain(..n).collect())
    }

    #[cfg(test)]
    pub(super) fn child(&self) -> &children::Tracked {
        match &self.input {
            Input::Process { child, .. } => child,
            Input::Recorded(_) => panic!("recordings have no process"),
        }
    }

    pub(super) fn stop(&mut self) {
        self.broken = true;
        match &mut self.input {
            Input::Process { child, stdin } => {
                *stdin = None;
                signal_group(child.id(), "-KILL");
                let mut child = child.child();
                child.kill().ok();
                child.wait().ok();
            }
            #[cfg(test)]
            Input::Recorded(_) => {}
        }
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        if !self.broken {
            self.stop();
        }
    }
}
