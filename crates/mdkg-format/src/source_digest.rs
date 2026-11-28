//! A source target's digest: sha256 over a portable tree manifest.
//!
//! A target is a file or a folder. Its manifest lists every file under it,
//! one record per file, sorted by path, and its digest is the sha256 of
//! the manifest's bytes. The records hold each file's sha256, never a git
//! object id, so a target read from a SHA-1 repository, a SHA-256
//! repository or a local folder digests alike. The format is specified in
//! the format document (§8.2, "The tree digest"):
//!
//! ```text
//! manifest = "mdkg-source-tree 1" LF *record
//! record   = mode SP sha256-hex SP escaped-path LF
//! mode     = "100644" / "100755" / "120000"
//! ```
//!
//! - A path is relative to the target, its parts joined by `/`. A file
//!   target is one record whose path is empty.
//! - Records are sorted by their unescaped path bytes, and no path repeats.
//! - Escaping keeps the ASCII letters and digits and `-`, `.`, `_`, `~` and
//!   `/`; every other byte, UTF-8 or not, is `%` and two uppercase hex
//!   digits. So a record never holds a space, a newline or a NUL.
//! - A link (`120000`) records the sha256 of its target path's bytes.

use std::fmt;

use crate::hash::Digest;

/// The manifest's first line, which names its version.
pub const HEADER: &str = "mdkg-source-tree 1\n";

/// A file's mode, as git writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    /// `100644`
    Regular,
    /// `100755`
    Executable,
    /// `120000`: a symbolic link, whose content is its target path.
    Link,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "100644",
            Self::Executable => "100755",
            Self::Link => "120000",
        }
    }

    /// The mode git writes as `mode`, or `None` for anything but a file
    /// (a folder, a submodule).
    pub fn from_git(mode: &str) -> Option<Self> {
        match mode {
            "100644" => Some(Self::Regular),
            "100755" => Some(Self::Executable),
            "120000" => Some(Self::Link),
            _ => None,
        }
    }
}

/// One file of a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the target, parts joined by `/`; empty for a file
    /// target. Bytes: git doesn't require UTF-8.
    pub path: Vec<u8>,
    pub mode: Mode,
    /// The sha256 of the file's bytes (a link's: its target path's).
    pub content: Digest,
}

impl Entry {
    /// The entry for a file's bytes.
    pub fn of(path: impl Into<Vec<u8>>, mode: Mode, bytes: &[u8]) -> Self {
        Self {
            path: path.into(),
            mode,
            content: Digest::of_bytes(bytes),
        }
    }
}

/// Why a set of entries has no manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestError(pub String);

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DigestError {}

/// The manifest's bytes. Entries may come in any order. Refused: no
/// entries; a path that isn't relative or holds an empty, `.` or `..` part
/// or a NUL; an empty path beside any other entry; a repeated path.
pub fn manifest(entries: &[Entry]) -> Result<Vec<u8>, DigestError> {
    if entries.is_empty() {
        return Err(DigestError("a target has no files".into()));
    }
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for pair in sorted.windows(2) {
        if pair[0].path == pair[1].path {
            return Err(DigestError(format!(
                "the path {} is listed twice",
                escape(&pair[0].path)
            )));
        }
    }
    for entry in &sorted {
        if entry.path.is_empty() {
            if sorted.len() > 1 {
                return Err(DigestError(
                    "a file target has one entry, with an empty path".into(),
                ));
            }
        } else {
            check_path(&entry.path)?;
        }
    }
    let mut out = HEADER.as_bytes().to_vec();
    for entry in sorted {
        out.extend_from_slice(entry.mode.as_str().as_bytes());
        out.push(b' ');
        out.extend_from_slice(entry.content.hex().as_bytes());
        out.push(b' ');
        out.extend_from_slice(escape(&entry.path).as_bytes());
        out.push(b'\n');
    }
    Ok(out)
}

/// The target's digest: the sha256 of its [`manifest`].
pub fn digest(entries: &[Entry]) -> Result<Digest, DigestError> {
    manifest(entries).map(|m| Digest::of_bytes(&m))
}

/// A path as a manifest writes it: see the module's documentation.
pub fn escape(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Refuses a path that isn't relative, or whose parts are empty, `.` or
/// `..`, or that holds a NUL.
pub fn check_path(path: &[u8]) -> Result<(), DigestError> {
    let bad = path.contains(&0)
        || path
            .split(|&b| b == b'/')
            .any(|part| part.is_empty() || part == b"." || part == b"..");
    if bad {
        return Err(DigestError(format!(
            "{} isn't a relative path with plain parts",
            escape(path)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_sorted_escaped_and_versioned() {
        let entries = [
            Entry::of(b"b/z.md".to_vec(), Mode::Regular, b"z"),
            Entry::of(b"a b\n\xff.md".to_vec(), Mode::Executable, b"a"),
            Entry::of(b"link".to_vec(), Mode::Link, b"b/z.md"),
        ];
        let text = String::from_utf8(manifest(&entries).expect("manifest")).expect("ascii");
        let a = Digest::of_bytes(b"a");
        let z = Digest::of_bytes(b"z");
        let l = Digest::of_bytes(b"b/z.md");
        assert_eq!(
            text,
            format!(
                "mdkg-source-tree 1\n100755 {} a%20b%0A%FF.md\n100644 {} b/z.md\n120000 {} link\n",
                a.hex(),
                z.hex(),
                l.hex()
            )
        );
        // Order of input doesn't matter.
        let mut reversed = entries.to_vec();
        reversed.reverse();
        assert_eq!(digest(&entries), digest(&reversed));
    }

    #[test]
    fn a_file_target_is_one_record_with_an_empty_path() {
        let one = [Entry::of(Vec::new(), Mode::Regular, b"text\n")];
        let text = String::from_utf8(manifest(&one).expect("manifest")).expect("ascii");
        assert_eq!(
            text,
            format!(
                "mdkg-source-tree 1\n100644 {} \n",
                Digest::of_bytes(b"text\n").hex()
            )
        );
        // A folder holding that one file is a different target.
        let folder = [Entry::of(b"a.md".to_vec(), Mode::Regular, b"text\n")];
        assert_ne!(digest(&one), digest(&folder));
    }

    #[test]
    fn a_fixed_vector_pins_the_format() {
        // If this changes, every recorded digest drifts: the format moved.
        let entries = [
            Entry::of(b"guide.md".to_vec(), Mode::Regular, b"# Guide\n"),
            Entry::of(b"run.sh".to_vec(), Mode::Executable, b"#!/bin/sh\n"),
        ];
        // Computed independently: sha256 of the manifest text spelled out
        // by hand from the format.
        assert_eq!(
            digest(&entries).expect("digest").to_string(),
            "sha256:34b7dc7433a84bae455f3822bc941e802046ec41331e858b40f2f8e46185232c"
        );
    }

    #[test]
    fn bad_entries_are_refused() {
        let file = |p: &[u8]| Entry::of(p.to_vec(), Mode::Regular, b"x");
        assert!(manifest(&[]).is_err());
        for path in [&b"/abs"[..], b"a//b", b"./a", b"a/..", b"a\0b", b"a/"] {
            assert!(manifest(&[file(path)]).is_err(), "{path:?}");
        }
        assert!(manifest(&[file(b"a"), file(b"a")]).is_err());
        assert!(manifest(&[file(b""), file(b"a")]).is_err());
    }

    #[test]
    fn modes_read_from_git() {
        assert_eq!(Mode::from_git("100644"), Some(Mode::Regular));
        assert_eq!(Mode::from_git("100755"), Some(Mode::Executable));
        assert_eq!(Mode::from_git("120000"), Some(Mode::Link));
        assert_eq!(Mode::from_git("40000"), None);
        assert_eq!(Mode::from_git("160000"), None);
    }
}
