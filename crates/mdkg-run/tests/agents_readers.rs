//! Special files at the agents readers' leaf paths.

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mdkg_run::turn::index;
use mdkg_session::{journal, state};
use rustix::fs::{Mode, OFlags};

const AGENT: &str = "agent";
const TURN: &str = "019364c1-4e61-7a9e-814d-90668e298380";

#[derive(Clone, Copy, Debug)]
enum Reader {
    Journal,
    Newest,
    Tail,
    Index,
    State,
}

impl Reader {
    const ALL: [Self; 5] = [
        Self::Journal,
        Self::Newest,
        Self::Tail,
        Self::Index,
        Self::State,
    ];

    fn path(self, dir: &Path) -> PathBuf {
        match self {
            Self::Journal | Self::Newest | Self::Tail => journal::path(dir, AGENT, TURN),
            Self::Index => index::path(dir, AGENT),
            Self::State => state::state_path(dir, AGENT),
        }
    }

    fn read(self, dir: &Path) -> Result<(), String> {
        fn discard<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<(), String> {
            result.map(|_| ()).map_err(|e| e.to_string())
        }

        match self {
            Self::Journal => discard(journal::read(dir, AGENT, TURN)),
            Self::Newest => discard(journal::newest(dir, AGENT, TURN)),
            Self::Tail => discard(journal::Tail::new(dir, AGENT, TURN).read_new()),
            Self::Index => discard(index::read(dir, AGENT)),
            Self::State => discard(state::load::<serde_json::Value>(dir, AGENT)),
        }
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(reader: Reader) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = std::env::temp_dir().join(format!("mdkg-rf-{}", &id[20..]));
        let fixture = Self(dir);
        let path = fixture.path(reader);
        fs::create_dir_all(path.parent().expect("reader parent")).expect("reader directory");
        fixture
    }

    fn path(&self, reader: Reader) -> PathBuf {
        reader.path(&self.0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn agents_readers_reject_writerless_fifos() {
    for reader in Reader::ALL {
        let fixture = Fixture::new(reader);
        let path = fixture.path(reader);
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let dir = fixture.0.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || tx.send(reader.read(&dir)).unwrap());
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => {
                assert!(
                    result.unwrap_err().contains("not a regular file"),
                    "{reader:?}"
                );
                worker.join().unwrap();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Open and close the writer to free a reader stuck in
                // open. Bound this too in case it already left the FIFO.
                let deadline = Instant::now() + Duration::from_secs(1);
                while matches!(
                    rustix::fs::open(&path, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()),
                    Err(rustix::io::Errno::NXIO)
                ) && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if rx.recv_timeout(Duration::from_secs(1)).is_ok() {
                    worker.join().unwrap();
                }
                panic!("{reader:?} blocked on a writerless FIFO");
            }
            Err(e) => panic!("{reader:?}: {e}"),
        }
    }
}

#[test]
fn agents_readers_reject_symlinks() {
    for reader in Reader::ALL {
        let fixture = Fixture::new(reader);
        let regular = fixture.0.join("regular");
        fs::write(&regular, b"{}\n").unwrap();
        symlink(regular, fixture.path(reader)).unwrap();
        assert!(reader.read(&fixture.0).is_err(), "{reader:?}");
    }
}

#[test]
fn agents_readers_reject_sockets() {
    for reader in Reader::ALL {
        let fixture = Fixture::new(reader);
        let short = fixture.0.join("s");
        let _socket = UnixListener::bind(&short).unwrap();
        fs::rename(short, fixture.path(reader)).unwrap();
        assert!(reader.read(&fixture.0).is_err(), "{reader:?}");
    }
}
