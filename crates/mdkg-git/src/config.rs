//! A config file's snapshot listed in-process, as `git config --file -
//! --no-includes --null --list` lists it, with no `git` child process.
//!
//! Each entry is `<section>[.<subsection>].<key>`, a newline and the value,
//! then a NUL; a key with no `=` (an implicit true) is its name and a NUL.
//! Section and key names are lowercased; a quoted subsection keeps its case
//! and the old dotted form (`[section.sub]`) is lowercased, as git does.
//! Values are unquoted and unescaped as git reads them, and a key before
//! any section is listed by its name alone. Includes are never
//! followed. Anything gix can't parse fails, as git's exit does.
//!
//! [`set`] and [`unset`] write a config file in-process, as `git config
//! --file` writes it (`write`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gix::bstr::ByteSlice as _;
use gix::config::parse::{EventRef as Event, Events};

use crate::failure;

thread_local! {
    static PARSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many snapshots this thread has parsed, for tests that check a
/// listing is kept.
#[cfg(test)]
pub(crate) fn parses() -> u64 {
    PARSES.with(std::cell::Cell::get)
}

/// The listing of `bytes`, or an error for a config that doesn't parse.
pub(crate) fn listing(bytes: &[u8]) -> io::Result<Vec<u8>> {
    PARSES.with(|n| n.set(n.get() + 1));
    // Config values may be sensitive: no parse error echoes the input.
    let refused = || failure("a config snapshot couldn't be parsed");
    let events = Events::from_bytes(bytes, None).map_err(|_| refused())?;
    let mut out = Vec::new();
    let mut section: Option<Vec<u8>> = None;
    // The key read last, and the value parts read for it so far.
    let mut key: Option<Vec<u8>> = None;
    let mut partial: Option<Vec<u8>> = None;
    // Whether the key read last has an `=`: without one (an implicit
    // true) gix still reports an empty value, which git lists as no value.
    let mut assigned = false;
    let flush = |out: &mut Vec<u8>, key: &mut Option<Vec<u8>>| {
        if let Some(name) = key.take() {
            out.extend_from_slice(&name);
            out.push(0);
        }
    };
    let entry = |out: &mut Vec<u8>, name: Vec<u8>, raw: &[u8]| {
        out.extend_from_slice(&name);
        out.push(b'\n');
        out.extend_from_slice(gix::config::value::normalize(raw.as_bstr()).as_ref());
        out.push(0);
    };
    for event in events.iter() {
        match event {
            Event::SectionHeader {
                name,
                separator,
                subsection_name,
            } => {
                flush(&mut out, &mut key);
                let mut prefix = name.to_ascii_lowercase();
                if let Some(sub) = subsection_name {
                    prefix.push(b'.');
                    if separator.is_some_and(|s| s == ".") {
                        prefix.extend_from_slice(&sub.to_ascii_lowercase());
                    } else {
                        prefix.extend_from_slice(sub);
                    }
                }
                section = Some(prefix);
            }
            Event::SectionValueName(name) => {
                flush(&mut out, &mut key);
                // git lists a key before any section by its name alone.
                let mut full = section.clone().map_or_else(Vec::new, |mut p| {
                    p.push(b'.');
                    p
                });
                full.extend_from_slice(&name.to_ascii_lowercase());
                key = Some(full);
                assigned = false;
            }
            Event::Value(value) => {
                let name = key.take().ok_or_else(refused)?;
                if assigned {
                    entry(&mut out, name, value);
                } else {
                    out.extend_from_slice(&name);
                    out.push(0);
                }
            }
            Event::ValueNotDone(part) => {
                partial.get_or_insert_with(Vec::new).extend_from_slice(part);
            }
            Event::ValueDone(part) => {
                let mut whole = partial.take().unwrap_or_default();
                whole.extend_from_slice(part);
                let name = key.take().ok_or_else(refused)?;
                entry(&mut out, name, &whole);
            }
            Event::Comment { .. } | Event::Newline(_) | Event::Whitespace(_) => {}
            Event::KeyValueSeparator => assigned = true,
        }
    }
    flush(&mut out, &mut key);
    if partial.is_some() {
        return Err(refused());
    }
    Ok(out)
}

/// A parsed listing's entries, retaining the distinction between an implicit
/// boolean and an assigned empty value.
pub(crate) fn entries(listing: &[u8]) -> impl DoubleEndedIterator<Item = (&[u8], Option<&[u8]>)> {
    listing
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut fields = entry.splitn(2, |b| *b == b'\n');
            (fields.next().unwrap_or_default(), fields.next())
        })
}

/// Read an owned config snapshot from a regular file without following a
/// symlink or blocking on a FIFO. Check and read the same descriptor.
pub(crate) fn read_regular(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(failure(format!("{} isn't a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

type Listing = Rc<Vec<u8>>;

/// One replay shares bounded config snapshots between discovery and tracking.
#[derive(Default)]
pub(crate) struct ReplayConfig(RefCell<BTreeMap<PathBuf, Option<Listing>>>);

impl ReplayConfig {
    pub(crate) fn read(&self, path: &Path, own_config: bool) -> io::Result<Option<Listing>> {
        if let Some(listing) = self.0.borrow().get(path) {
            return Ok(listing.clone());
        }
        let cap = crate::REF_CONFIG_LIMIT;
        let bytes = if own_config {
            read_regular(path, cap + 1)
        } else {
            crate::read_capped(path, cap + 1)
        };
        let parsed = match bytes {
            Ok(bytes) if bytes.len() as u64 <= cap => Some(listing(&bytes)?),
            Ok(_) => {
                return Err(failure(
                    "Git config exceeds the tracking check's size limit",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && !own_config => None,
            Err(e) => return Err(e),
        };
        if let Some(listing) = &parsed
            && entries(listing)
                .any(|(key, _)| key.starts_with(b"includeif.") && key.ends_with(b".path"))
        {
            return Err(failure(
                "conditional Git config includes aren't supported for intent replay",
            ));
        }
        let parsed = parsed.map(Rc::new);
        self.0
            .borrow_mut()
            .insert(path.to_path_buf(), parsed.clone());
        Ok(parsed)
    }
}

mod write;
pub use write::{ConfigUpdate, WriteError, check_set, set, set_batch_cas, unset, unset_all};

/// Every entry the common config file alone sets, in the file's order, as
/// `git config --file <common>/config --no-includes --null --list` lists
/// them: the key (as [`crate::own_config_keys`] names it) and its value as
/// stored, `None` for a key with no `=`. Read in-process, from the same
/// bounded snapshot as [`crate::own_config_value`].
pub fn own_entries(common: &std::path::Path) -> io::Result<Vec<(String, Option<Vec<u8>>)>> {
    let bytes = crate::read_ref_config(&common.join("config"))?;
    if bytes.len() as u64 > crate::REF_CONFIG_LIMIT {
        return Err(failure("repository config exceeds its size limit"));
    }
    let list = crate::parse_config_snapshot(common, &bytes)?;
    Ok(list
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.iter().position(|b| *b == b'\n') {
            Some(at) => (
                String::from_utf8_lossy(&entry[..at]).into_owned(),
                Some(entry[at + 1..].to_vec()),
            ),
            None => (String::from_utf8_lossy(entry).into_owned(), None),
        })
        .collect())
}

#[cfg(test)]
mod write_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_a_config_as_git_does() {
        // Expected bytes captured with Git 2.50.1:
        // git config --file - --no-includes --null --list
        let cases: &[(&[u8], &[u8])] = &[
            (b"", b""),
            (
                b"[core]\n\tbare = false\n\trepositoryformatversion = 0\n",
                b"core.bare\nfalse\0core.repositoryformatversion\n0\0",
            ),
            (b"[Core]\n\tBare = TRUE\n", b"core.bare\nTRUE\0"),
            (
                b"[remote \"Origin\"]\n\turl = x\n[branch.Main]\n\tremote = Origin\n",
                b"remote.Origin.url\nx\0branch.main.remote\nOrigin\0",
            ),
            (
                b"[mdkg \"graph.01ab\"]\n\tref = refs/heads/graph\n[mdkg]\n\tmainRef = main\n",
                b"mdkg.graph.01ab.ref\nrefs/heads/graph\0mdkg.mainref\nmain\0",
            ),
            (
                b"[hook \"a\"]\n\tcommand = echo hi\n\tevent = pre-commit\n\tenabled\n",
                b"hook.a.command\necho hi\0hook.a.event\npre-commit\0hook.a.enabled\0",
            ),
            (
                b"[a]\n\tflag\n\tempty =\n\tnext = 1\n",
                b"a.flag\0a.empty\n\0a.next\n1\0",
            ),
            (
                b"[a]\n\tquoted = \"  two  spaces \"\n\tescaped = a\\tb\\\\c\\\"d\n",
                b"a.quoted\n  two  spaces \0a.escaped\na\tb\\c\"d\0",
            ),
            (
                b"[a]\n\tcomment = value ; trailing\n\thash = v # c\n\tin = \"x ; y\"\n",
                b"a.comment\nvalue\0a.hash\nv\0a.in\nx ; y\0",
            ),
            (
                b"[a]\n\tcont = one \\\n  two\n\tafter = 3\n",
                b"a.cont\none   two\0a.after\n3\0",
            ),
            (b"[a]\r\n\tcrlf = yes\r\n", b"a.crlf\nyes\0"),
            (b"# leading comment\n; another\n[a]\n\tk = v\n", b"a.k\nv\0"),
            (
                b"[a]\n\tdup = 1\n\tdup = 2\n[A]\n\tdup = 3\n",
                b"a.dup\n1\0a.dup\n2\0a.dup\n3\0",
            ),
            (
                b"[a \"sub \\\"q\\\" x\"]\n\tk = v\n",
                b"a.sub \"q\" x.k\nv\0",
            ),
            (
                b"[extensions]\n\trefStorage = files\n\tobjectFormat = sha1\n",
                b"extensions.refstorage\nfiles\0extensions.objectformat\nsha1\0",
            ),
            (b"[a]\n\tk = trailing   \n", b"a.k\ntrailing\0"),
            (
                b"k = before any section\n[a]\n\tk = v\n",
                b"k\nbefore any section\0a.k\nv\0",
            ),
        ];
        for &(config, expected) in cases {
            let actual = listing(config).expect("listed in-process");
            assert_eq!(
                actual.as_bstr(),
                expected.as_bstr(),
                "for {:?}",
                config.as_bstr()
            );
        }
    }

    /// The common config's entries in the file's order, each value as
    /// stored and a key with no `=` valueless: what `--get-regexp`
    /// callers read with no `git` started.
    #[test]
    fn own_entries_lists_the_common_config_in_order() {
        let dir = std::env::temp_dir().join(format!("mdkg-git-own-entries-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config"),
            "[mdkg \"graph.B\"]\n\tref = refs/heads/b \n[mdkg \"graph.A\"]\n\tref\n\tdir = \" x\"\n",
        )
        .unwrap();
        let runs = crate::git_runs();
        let got = own_entries(&dir).unwrap();
        assert_eq!(crate::git_runs(), runs, "read in-process");
        std::fs::remove_dir_all(&dir).ok();
        let want: Vec<(String, Option<Vec<u8>>)> = vec![
            ("mdkg.graph.B.ref".into(), Some(b"refs/heads/b".to_vec())),
            ("mdkg.graph.A.ref".into(), None),
            ("mdkg.graph.A.dir".into(), Some(b" x".to_vec())),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn a_config_git_refuses_is_refused() {
        let cases: &[&[u8]] = &[b"[a\n\tk = v\n", b"[a]\n\tk = \"unterminated\n"];
        for case in cases {
            assert!(
                listing(case).is_err(),
                "refused in-process: {:?}",
                case.as_bstr()
            );
        }
    }
}
