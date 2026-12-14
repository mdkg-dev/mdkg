//! The export receipt: a tree's digest, the receipt that names it, and its
//! strict parse. One implementation, which both the export's producer and
//! `xtask check --ci-env` call.
//!
//! **A format freeze.** The digest's framing, its order and the receipt's
//! bytes are pinned by the golden vectors V1 and V2 in this module's tests.
//! Any change to either is `mdkg.export.receipt.v2`, never an edit of v1.
//!
//! **The digest** is SHA-256 over every regular file under the folder, in
//! unsigned byte order of its full path, each framed as `path NUL mode NUL
//! length NUL bytes`. `path` is the raw name bytes joined by `/`, relative
//! to the folder, as the directory gives them, with no Unicode
//! normalization. `mode` is `100755` when the owner execute bit (`0o100`)
//! is set, else `100644`. `length` is canonical decimal ASCII. Folders add
//! nothing.
//!
//! **The walk** reads nothing through a link. [`open`] is a metadata-only
//! pre-pass over the whole tree. It holds each folder open
//! (`O_DIRECTORY|O_NOFOLLOW`, its identity equal to its `statat`) and counts
//! entries while their listing is read. Each entry is classified by
//! `statat(SYMLINK_NOFOLLOW)` alone, so a link, FIFO, socket, device or
//! `.git` is refused without being opened. Each folder's entries are sorted
//! with a folder keyed `name/` (git's tree order, which equals byte order
//! of the full paths). [`Tree::digest_each`] then reads each regular file
//! once, opened `O_NONBLOCK|O_NOCTTY|O_NOFOLLOW` from its held folder and
//! checked by descriptor. A read that stops short, a further read that
//! isn't EOF, or a second `fstat` whose size, mtime or ctime differs is a
//! change. The one buffer that is hashed is the one handed to the visitor,
//! so the bytes hashed are the bytes a caller commits.
//!
//! **What the second `fstat` can't see.** A file's times move only at the
//! filesystem's timestamp granularity. Linux stamps a write from its coarse
//! clock, one scheduler tick (1-10 ms), so a same-size rewrite in the tick of
//! the file's last change leaves size, mtime and ctime as they were. This
//! walk can't see that rewrite; growth and truncation it always sees, through
//! the reads. A caller that needs the tree unchanged compares the digest with
//! a receipt and digests again before it relies on the tree (xtask's
//! `--ci-env`). The bytes hashed are still the bytes handed on, whatever
//! happened during the read.
//!
//! **Cancelling** ([`Cancel`]): both passes take the caller's check and
//! consult it before each system call that reads the tree, never inside
//! one, and once more before they return. A cancelled walk returns
//! [`Refusal::Cancelled`], no digest and no partial tree, and has closed
//! every descriptor it opened.
//!
//! Designed against mistakes, not a hostile process.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use mdkg_format::hash::Hasher;
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The only schema this version reads or writes.
pub const SCHEMA: &str = "mdkg.export.receipt.v1";
/// The largest receipt read, in bytes.
pub const MAX_RECEIPT_BYTES: usize = 4096;
/// The most path components a file or folder may have.
pub const MAX_DEPTH: usize = 64;
/// The machine profile's keys for [`Limits`].
pub const ENTRIES_KEY: &str = "ci_env_max_entries";
pub const BYTES_KEY: &str = "ci_env_max_bytes";

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// An export's receipt: the commit exported and its tree's digest, both
/// lowercase hex (a 40 or 64 digit commit id, a 64 digit digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    head: String,
    tree_digest: String,
}

/// Why a receipt was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptError {
    /// Not a receipt of any schema: too large, a byte-order mark, not
    /// JSON, no string `schema`, or a v1 receipt with a missing, unknown or
    /// repeated key or a malformed value.
    Invalid(String),
    /// Well-formed JSON naming a schema other than [`SCHEMA`].
    Unsupported(String),
}

impl fmt::Display for ReceiptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReceiptError::Invalid(why) => write!(f, "the receipt is invalid: {why}"),
            ReceiptError::Unsupported(_) => write!(
                f,
                "the receipt's schema is unsupported; this verifier reads only {SCHEMA}"
            ),
        }
    }
}

impl std::error::Error for ReceiptError {}

/// The first step's view: only `schema`, any other key ignored. A derived
/// struct, never `serde_json::Value`, which keeps the last of two
/// duplicate keys.
#[derive(Deserialize)]
struct Peek {
    schema: String,
}

/// The second step's view: exactly the v1 keys.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Strict {
    #[serde(rename = "schema")]
    _schema: String,
    head: String,
    tree_digest: String,
}

fn safe_json_error(e: &serde_json::Error) -> String {
    let kind = match e.classify() {
        serde_json::error::Category::Syntax => "JSON syntax error",
        serde_json::error::Category::Data => "invalid receipt JSON",
        serde_json::error::Category::Eof => "unexpected end of JSON",
        serde_json::error::Category::Io => "JSON read error",
    };
    format!("{kind} at line {}, column {}", e.line(), e.column())
}

fn lower_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Receipt {
    /// A receipt for `head` with `tree_digest`, refused unless both are
    /// lowercase hex of the right lengths.
    pub fn new(head: &str, tree_digest: &str) -> Result<Receipt, ReceiptError> {
        if !lower_hex(head, &[40, 64]) {
            return Err(ReceiptError::Invalid(
                "head must be a full lowercase commit id (40 or 64 hex digits)".into(),
            ));
        }
        if !lower_hex(tree_digest, &[64]) {
            return Err(ReceiptError::Invalid(
                "tree_digest must be 64 lowercase hex digits".into(),
            ));
        }
        Ok(Receipt {
            head: head.to_owned(),
            tree_digest: tree_digest.to_owned(),
        })
    }

    /// Parses a receipt in two steps: a lenient peek at `schema` (another
    /// schema is [`ReceiptError::Unsupported`], whatever else it holds),
    /// then a strict parse of exactly the v1 keys. JSON whitespace is
    /// allowed between tokens and after the value; any other trailing byte
    /// and a leading byte-order mark are refused.
    pub fn parse(bytes: &[u8]) -> Result<Receipt, ReceiptError> {
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err(ReceiptError::Invalid(format!(
                "{} bytes, over the {MAX_RECEIPT_BYTES}-byte limit",
                bytes.len()
            )));
        }
        if bytes.starts_with(UTF8_BOM) {
            return Err(ReceiptError::Invalid(
                "it starts with a byte-order mark".into(),
            ));
        }
        // serde skips an ignored string without checking its UTF-8, and a
        // derived struct also reads a JSON array. Check both first so only
        // a well-formed object can name another schema.
        let text = std::str::from_utf8(bytes)
            .map_err(|e| ReceiptError::Invalid(format!("not UTF-8 at byte {}", e.valid_up_to())))?;
        if !text
            .trim_start_matches([' ', '\t', '\n', '\r'])
            .starts_with('{')
        {
            return Err(ReceiptError::Invalid("not a JSON object".into()));
        }
        let peek: Peek =
            serde_json::from_str(text).map_err(|e| ReceiptError::Invalid(safe_json_error(&e)))?;
        if peek.schema != SCHEMA {
            return Err(ReceiptError::Unsupported(peek.schema));
        }
        let strict: Strict =
            serde_json::from_str(text).map_err(|e| ReceiptError::Invalid(safe_json_error(&e)))?;
        Receipt::new(&strict.head, &strict.tree_digest)
    }

    /// The receipt's exact bytes: the three keys in this order, no spaces,
    /// and one line feed.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"schema\":\"{SCHEMA}\",\"head\":\"{}\",\"tree_digest\":\"{}\"}}\n",
            self.head, self.tree_digest
        )
    }

    pub fn head(&self) -> &str {
        &self.head
    }

    pub fn tree_digest(&self) -> &str {
        &self.tree_digest
    }
}

/// The walk's configurable budgets. Depth ([`MAX_DEPTH`]) and descriptors
/// (depth + 2) are fixed by the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Folders and files, counted as their listings are read.
    pub max_entries: u64,
    /// The regular files' summed sizes.
    pub max_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_entries: 200_000,
            max_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

impl Limits {
    /// The limits a machine profile (its parsed JSON object) sets under
    /// [`ENTRIES_KEY`] and [`BYTES_KEY`]. An absent or null key keeps the
    /// default; anything but a whole number above 0 is refused, naming the
    /// key. The producer and the verifier both resolve them here, so they
    /// share them.
    pub fn from_profile(profile: &Map<String, Value>) -> Result<Limits, String> {
        Self::from_profile_values(
            [ENTRIES_KEY, BYTES_KEY].map(|key| profile.get(key).filter(|value| !value.is_null())),
            Value::as_u64,
        )
    }

    pub(crate) fn from_profile_values<T>(
        [entries, bytes]: [Option<T>; 2],
        number: impl Fn(T) -> Option<u64>,
    ) -> Result<Limits, String> {
        let defaults = Limits::default();
        let read = |key: &str, default: u64, value: Option<T>| match value {
            None => Ok(default),
            Some(value) => number(value)
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("profile {key}: must be a whole number above 0")),
        };
        Ok(Limits {
            max_entries: read(ENTRIES_KEY, defaults.max_entries, entries)?,
            max_bytes: read(BYTES_KEY, defaults.max_bytes, bytes)?,
        })
    }
}

/// A file's or folder's identity: its device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    dev: rustix::fs::Dev,
    ino: u64,
}

impl FileId {
    pub fn of(stat: &Stat) -> FileId {
        FileId {
            dev: stat.st_dev,
            ino: stat.st_ino,
        }
    }
}

/// What the pre-pass found at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
}

/// An entry the walk refuses on sight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    Link,
    Fifo,
    Socket,
    Device,
    /// A `.git` in any case.
    Git,
    /// A type the platform reports that none of the others is.
    Other,
    /// The folder asked about is a link or not a folder.
    NotAFolder,
    /// The export root ends in a dot component. `parent` indicates `..`.
    RootDot {
        parent: bool,
    },
}

/// The caller's cancellation check: true means stop. [`open`] consults it
/// before each folder is opened for listing, before each step of the
/// listing (each of which may read the next batch of entries), and before
/// each entry's `statat`. [`Tree::digest_each`] consults it before each
/// entry in digest order (each folder's `openat`, each file's open), before
/// each read of a file's bytes and before the read that must find its end.
/// Both consult it once more before they return, so a walk whose check
/// said stop returns no result. It must be cheap and must not block, such
/// as an atomic flag's load or a comparison with the caller's own
/// deadline; the walk reads no clock of its own.
///
/// **Its limit:** it runs between system calls, so it can't interrupt one
/// that stalls (a `statat`, `openat`, directory read or `read` on a hung
/// filesystem). A caller with a deadline stops waiting for the walk at
/// that deadline and discards a late result.
pub type Cancel<'a> = &'a dyn Fn() -> bool;

/// A check that never cancels: what [`digest`] passes.
pub const NEVER: Cancel<'static> = &|| false;

/// Which budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    Entries,
    Bytes,
    Depth,
}

/// Why a walk stopped. Paths are relative to the folder walked (empty for
/// the folder itself).
#[derive(Debug)]
pub enum Refusal {
    Special {
        path: Vec<u8>,
        kind: Special,
    },
    /// The tree holds no regular file.
    NoFiles,
    Budget(Budget),
    /// The caller's [`Cancel`] check said stop. `entries` is how many
    /// entries the walk had reached (listed, in [`open`]; visited in digest
    /// order, in [`Tree::digest_each`]), and `bytes` the file bytes it had
    /// read, a partly read file's included (always 0 from [`open`], which
    /// reads no file).
    Cancelled {
        entries: u64,
        bytes: u64,
    },
    /// The tree changed during the walk.
    Changed {
        path: Vec<u8>,
        what: &'static str,
    },
    /// An entry couldn't be read.
    Io {
        path: Vec<u8>,
        error: io::Error,
    },
    /// The visitor's own error.
    Visit {
        path: Vec<u8>,
        error: io::Error,
    },
}

fn shown(path: &[u8]) -> String {
    if path.is_empty() {
        ".".into()
    } else {
        String::from_utf8_lossy(path).into_owned()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Special { path, kind } => {
                let what = match kind {
                    Special::Link => "a symbolic link",
                    Special::Fifo => "a FIFO",
                    Special::Socket => "a socket",
                    Special::Device => "a device",
                    Special::Git => "a .git entry",
                    Special::Other => "neither a file nor a folder",
                    Special::NotAFolder => "a link or not a folder",
                    Special::RootDot { parent } => {
                        let component = if *parent { ".." } else { "." };
                        return write!(
                            f,
                            "the export root path ends in '{component}'. Pass the export directory by name"
                        );
                    }
                };
                write!(f, "{} is {what}, which an export may not hold", shown(path))
            }
            Refusal::NoFiles => write!(f, "the tree holds no regular file"),
            Refusal::Budget(Budget::Entries) => {
                write!(f, "the tree has more entries than its limit")
            }
            Refusal::Budget(Budget::Bytes) => {
                write!(f, "the tree's files are larger than its limit")
            }
            Refusal::Budget(Budget::Depth) => {
                write!(f, "the tree is deeper than {MAX_DEPTH} components")
            }
            Refusal::Cancelled { entries, bytes } => write!(
                f,
                "the walk was cancelled after {entries} entries and {bytes} bytes read"
            ),
            Refusal::Changed { path, what } => {
                write!(f, "{} changed while it was read: {what}", shown(path))
            }
            Refusal::Io { path, error } => write!(f, "{} can't be read: {error}", shown(path)),
            Refusal::Visit { path, error } => write!(f, "{}: {error}", shown(path)),
        }
    }
}

impl std::error::Error for Refusal {}

/// One regular file, as the visitor sees it.
pub struct File<'a> {
    /// Its path relative to the folder walked, `/`-joined.
    pub path: &'a [u8],
    /// The owner execute bit, from `stat`.
    pub executable: bool,
    /// The bytes hashed.
    pub bytes: &'a [u8],
    /// The descriptor's `fstat` before the read.
    pub stat: &'a Stat,
}

impl fmt::Debug for File<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File")
            .field("path", &shown(self.path))
            .field("executable", &self.executable)
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// A finished digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digested {
    /// 64 lowercase hex digits.
    pub hex: String,
    pub files: u64,
    pub bytes: u64,
}

/// One entry of the pre-pass, in digest order.
#[derive(Debug)]
struct Node {
    path: Vec<u8>,
    /// Where its own name starts in `path`.
    name_at: usize,
    /// Its path's component count.
    depth: usize,
    kind: Kind,
    id: FileId,
    size: u64,
}

impl Node {
    fn name(&self) -> &OsStr {
        OsStr::from_bytes(&self.path[self.name_at..])
    }
}

/// A tree the pre-pass accepted: its root held open, every entry listed.
#[derive(Debug)]
pub struct Tree {
    root: OwnedFd,
    nodes: Vec<Node>,
}

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

fn io_at(path: &[u8], error: impl Into<io::Error>) -> Refusal {
    Refusal::Io {
        path: path.to_vec(),
        error: error.into(),
    }
}

/// The digest of the tree at `dir`: [`open`], then [`Tree::digest_each`]
/// with nothing to visit and a check that [never](NEVER) cancels. What the
/// export's producer calls.
pub fn digest(dir: &Path, limits: &Limits) -> Result<Digested, Refusal> {
    open(dir, limits, None, NEVER)?.digest_each(&mut |_| Ok(()), NEVER)
}

/// The metadata-only pre-pass over the tree at `dir`: no file is opened.
/// `own_git`, when given, is a root `.git` folder the caller made, left out
/// of the walk only while it has that identity; any other `.git` is
/// refused. `cancel` is consulted between entries ([`Cancel`]).
pub fn open(
    dir: &Path,
    limits: &Limits,
    own_git: Option<FileId>,
    cancel: Cancel<'_>,
) -> Result<Tree, Refusal> {
    let root = open_root(dir)?;
    let mut walk = PrePass {
        limits,
        own_git,
        cancel,
        entries: 0,
        bytes: 0,
        files: 0,
        nodes: Vec::new(),
    };
    walk.folder(&root, &[], 0)?;
    if walk.files == 0 {
        return Err(Refusal::NoFiles);
    }
    walk.go_on()?;
    Ok(Tree {
        root,
        nodes: walk.nodes,
    })
}

fn root_refusal(kind: Special) -> Refusal {
    Refusal::Special {
        path: Vec::new(),
        kind,
    }
}

/// The folder `dir` names, its last component never followed. A trailing
/// slash makes `O_NOFOLLOW` follow a final link on Darwin, and a final `.` or
/// `..` names a folder through its parent: trailing slashes are dropped, a
/// final `.` or `..` is refused, and the descriptor must be the folder an
/// `lstat` of the same name sees.
fn open_root(dir: &Path) -> Result<OwnedFd, Refusal> {
    let bytes = dir.as_os_str().as_bytes();
    let end = bytes.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    let name: &[u8] = if end == 0 && !bytes.is_empty() {
        b"/"
    } else {
        &bytes[..end]
    };
    let last = name.rsplit(|b| *b == b'/').next().unwrap_or_default();
    match last {
        b"." => return Err(root_refusal(Special::RootDot { parent: false })),
        b".." => return Err(root_refusal(Special::RootDot { parent: true })),
        _ if name.is_empty() => return Err(root_refusal(Special::NotAFolder)),
        _ => {}
    }
    let name = OsStr::from_bytes(name);
    let fd = match rustix::fs::openat(CWD, name, FOLDER, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            return Err(root_refusal(Special::NotAFolder));
        }
        Err(e) => return Err(io_at(b"", e)),
    };
    let named =
        rustix::fs::statat(CWD, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| io_at(b"", e))?;
    let held = rustix::fs::fstat(&fd).map_err(|e| io_at(b"", e))?;
    if FileType::from_raw_mode(named.st_mode) != FileType::Directory
        || FileId::of(&named) != FileId::of(&held)
    {
        return Err(root_refusal(Special::NotAFolder));
    }
    Ok(fd)
}

struct PrePass<'a> {
    limits: &'a Limits,
    own_git: Option<FileId>,
    cancel: Cancel<'a>,
    entries: u64,
    bytes: u64,
    files: u64,
    nodes: Vec<Node>,
}

impl PrePass<'_> {
    /// [`Refusal::Cancelled`] when the caller's check says stop.
    fn go_on(&self) -> Result<(), Refusal> {
        if (self.cancel)() {
            return Err(Refusal::Cancelled {
                entries: self.entries,
                bytes: 0,
            });
        }
        Ok(())
    }

    /// Whether `name` in the root `fd` is the caller's own `.git`, by its
    /// identity.
    fn is_own_git(&self, fd: &OwnedFd, name: &[u8]) -> bool {
        let Some(own) = self.own_git else {
            return false;
        };
        name.eq_ignore_ascii_case(b".git")
            && rustix::fs::statat(fd, OsStr::from_bytes(name), AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileId::of(&stat) == own)
    }

    /// Lists the folder `fd` (at `prefix`, `depth` components deep) and
    /// everything under it, appending in digest order.
    fn folder(&mut self, fd: &OwnedFd, prefix: &[u8], depth: usize) -> Result<(), Refusal> {
        self.go_on()?;
        let mut names: Vec<Vec<u8>> = Vec::new();
        let listing = rustix::fs::Dir::read_from(fd).map_err(|e| io_at(prefix, e))?;
        for entry in listing {
            // Asked before each further step of the listing, any of which may
            // read the next batch; the first step is asked about above.
            self.go_on()?;
            let entry = entry.map_err(|e| io_at(prefix, e))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            // The caller's own root .git is left out before it's counted.
            if depth == 0 && self.is_own_git(fd, name) {
                continue;
            }
            self.entries += 1;
            if self.entries > self.limits.max_entries {
                return Err(Refusal::Budget(Budget::Entries));
            }
            names.push(name.to_vec());
        }
        let depth = depth + 1;
        let mut here = Vec::with_capacity(names.len());
        for name in names {
            let mut path = prefix.to_vec();
            if !path.is_empty() {
                path.push(b'/');
            }
            let name_at = path.len();
            path.extend_from_slice(&name);
            self.go_on()?;
            let stat = rustix::fs::statat(fd, OsStr::from_bytes(&name), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| io_at(&path, e))?;
            if name.eq_ignore_ascii_case(b".git") {
                return Err(Refusal::Special {
                    path,
                    kind: Special::Git,
                });
            }
            let kind = match classify(FileType::from_raw_mode(stat.st_mode)) {
                Ok(kind) => kind,
                Err(kind) => return Err(Refusal::Special { path, kind }),
            };
            if depth > MAX_DEPTH {
                return Err(Refusal::Budget(Budget::Depth));
            }
            let size = match kind {
                Kind::File => {
                    let size = u64::try_from(stat.st_size).map_err(|_| Refusal::Changed {
                        path: path.clone(),
                        what: "a negative size",
                    })?;
                    self.bytes = self.bytes.saturating_add(size);
                    if self.bytes > self.limits.max_bytes {
                        return Err(Refusal::Budget(Budget::Bytes));
                    }
                    self.files += 1;
                    size
                }
                Kind::Folder => 0,
            };
            here.push(Node {
                path,
                name_at,
                depth,
                kind,
                id: FileId::of(&stat),
                size,
            });
        }
        // Git's tree order: a folder sorts as its name and a slash, which
        // is byte order of the full paths below it (vector V2).
        here.sort_by_key(sort_key);
        for node in here {
            let (kind, id, depth) = (node.kind, node.id, node.depth);
            let path = node.path.clone();
            let name = node.name().to_owned();
            self.nodes.push(node);
            if kind == Kind::Folder {
                let child = open_folder(fd, &name, &path, id)?;
                self.folder(&child, &path, depth)?;
            }
        }
        Ok(())
    }
}

/// A file or a folder, or the special entry the walk refuses.
fn classify(file_type: FileType) -> Result<Kind, Special> {
    match file_type {
        FileType::RegularFile => Ok(Kind::File),
        FileType::Directory => Ok(Kind::Folder),
        FileType::Symlink => Err(Special::Link),
        FileType::Fifo => Err(Special::Fifo),
        FileType::Socket => Err(Special::Socket),
        FileType::CharacterDevice | FileType::BlockDevice => Err(Special::Device),
        _ => Err(Special::Other),
    }
}

fn sort_key(node: &Node) -> Vec<u8> {
    let mut key = node.path[node.name_at..].to_vec();
    if node.kind == Kind::Folder {
        key.push(b'/');
    }
    key
}

/// The folder `name` in `parent`, never through a link, with the identity
/// the pre-pass saw.
fn open_folder(
    parent: &OwnedFd,
    name: &OsStr,
    path: &[u8],
    id: FileId,
) -> Result<OwnedFd, Refusal> {
    let fd = rustix::fs::openat(parent, name, FOLDER, Mode::empty()).map_err(|e| match e {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => Refusal::Changed {
            path: path.to_vec(),
            what: "no longer the folder listed",
        },
        e => io_at(path, e),
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| io_at(path, e))?;
    if FileId::of(&stat) != id {
        return Err(Refusal::Changed {
            path: path.to_vec(),
            what: "no longer the folder listed",
        });
    }
    Ok(fd)
}

/// The tests' change seam: runs between a file's first `fstat` and its read.
#[cfg(test)]
type ReadHook = Box<dyn FnMut(&[u8])>;

#[cfg(test)]
thread_local! {
    static DURING_READ: std::cell::RefCell<Option<ReadHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn during_read(path: &[u8]) {
    DURING_READ.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(path);
        }
    });
}

#[cfg(not(test))]
fn during_read(_: &[u8]) {}

impl Tree {
    /// The root folder's identity, from the descriptor this tree holds open.
    pub fn root_id(&self) -> io::Result<FileId> {
        rustix::fs::fstat(&self.root)
            .map(|stat| FileId::of(&stat))
            .map_err(Into::into)
    }

    /// Every path the pre-pass accepted, with its kind, in digest order.
    pub fn paths(&self) -> impl Iterator<Item = (&[u8], Kind)> {
        self.nodes.iter().map(|n| (n.path.as_slice(), n.kind))
    }

    /// Reads each regular file once, in digest order, hashing it and
    /// handing the same bytes to `visit`. A visitor error stops the walk
    /// ([`Refusal::Visit`]); so does `cancel`, consulted before each entry
    /// ([`Cancel`]).
    pub fn digest_each(
        self,
        visit: &mut dyn FnMut(File<'_>) -> io::Result<()>,
        cancel: Cancel<'_>,
    ) -> Result<Digested, Refusal> {
        let mut hasher = Hasher::new();
        let (mut files, mut bytes) = (0u64, 0u64);
        // held[d] is the folder at depth d: the root, then the folders on
        // the way to the current entry.
        let mut held: Vec<OwnedFd> = vec![self.root];
        let mut entries = 0u64;
        let go_on = |entries: u64, bytes: u64| {
            if cancel() {
                return Err(Refusal::Cancelled { entries, bytes });
            }
            Ok(())
        };
        for node in &self.nodes {
            go_on(entries, bytes)?;
            held.truncate(node.depth);
            let parent = held.last().ok_or_else(|| Refusal::Changed {
                path: node.path.clone(),
                what: "its folder was not held",
            })?;
            match node.kind {
                Kind::Folder => {
                    let fd = open_folder(parent, node.name(), &node.path, node.id)?;
                    held.push(fd);
                }
                Kind::File => {
                    let (stat, content) =
                        read_once(parent, node, &|read| go_on(entries, bytes + read))?;
                    let executable = stat.st_mode & 0o100 != 0;
                    hasher.update(&node.path);
                    hasher.update(b"\0");
                    hasher.update(if executable { b"100755" } else { b"100644" });
                    hasher.update(b"\0");
                    hasher.update(content.len().to_string().as_bytes());
                    hasher.update(b"\0");
                    hasher.update(&content);
                    visit(File {
                        path: &node.path,
                        executable,
                        bytes: &content,
                        stat: &stat,
                    })
                    .map_err(|error| Refusal::Visit {
                        path: node.path.clone(),
                        error,
                    })?;
                    files += 1;
                    bytes += node.size;
                }
            }
            entries += 1;
        }
        // A check that said stop during the last file's visit still wins: no
        // digest for a cancelled walk.
        go_on(entries, bytes)?;
        Ok(Digested {
            hex: hasher.finish().hex().to_owned(),
            files,
            bytes,
        })
    }
}

fn changed(node: &Node, what: &'static str) -> Refusal {
    Refusal::Changed {
        path: node.path.clone(),
        what,
    }
}

/// The file `node` in `parent`, read once: the descriptor's `fstat` and
/// exactly its bytes. `go_on` is asked, with the bytes read so far, before
/// each read.
fn read_once(
    parent: &OwnedFd,
    node: &Node,
    go_on: &dyn Fn(u64) -> Result<(), Refusal>,
) -> Result<(Stat, Vec<u8>), Refusal> {
    use std::io::Read as _;
    let fd = rustix::fs::openat(parent, node.name(), FILE, Mode::empty()).map_err(|e| match e {
        rustix::io::Errno::LOOP => changed(node, "no longer the file listed"),
        e => io_at(&node.path, e),
    })?;
    let before = rustix::fs::fstat(&fd).map_err(|e| io_at(&node.path, e))?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || FileId::of(&before) != node.id
    {
        return Err(changed(node, "no longer the file listed"));
    }
    if u64::try_from(before.st_size).ok() != Some(node.size) {
        return Err(changed(node, "its size changed after it was listed"));
    }
    during_read(&node.path);
    let size = usize::try_from(node.size).map_err(|_| changed(node, "too large to hold"))?;
    let mut content = vec![0u8; size];
    let mut file = std::fs::File::from(fd);
    let mut filled = 0;
    while filled < size {
        go_on(filled as u64)?;
        match file.read(&mut content[filled..]) {
            Ok(0) => return Err(changed(node, "it ended early")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_at(&node.path, e)),
        }
    }
    let mut extra = [0u8; 1];
    loop {
        go_on(filled as u64)?;
        match file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(changed(node, "it grew")),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_at(&node.path, e)),
        }
    }
    let after = rustix::fs::fstat(&file).map_err(|e| io_at(&node.path, e))?;
    let same = after.st_size == before.st_size
        && after.st_mtime == before.st_mtime
        && after.st_mtime_nsec == before.st_mtime_nsec
        && after.st_ctime == before.st_ctime
        && after.st_ctime_nsec == before.st_ctime_nsec;
    if !same {
        return Err(changed(node, "it was written during the read"));
    }
    Ok((before, content))
}

#[cfg(test)]
mod tests;
