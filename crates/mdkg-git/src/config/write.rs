//! `git config --file`'s writes, in-process: [`set`] and [`unset`] leave
//! the bytes `git config --file <file> <key> <value>` and `--unset <key>`
//! leave, under git's `<file>.lock` protocol (`crate::lockfile`). The
//! file is parsed as git's parser parses it (config.c's
//! `git_parse_source`), refused wherever git refuses it, and spliced as
//! `git_config_set_multivar_in_file_gently` splices it.

use std::io;
use std::path::{Path, PathBuf};

/// Why a config write was refused. The file is unchanged in every case.
#[derive(Debug)]
pub enum WriteError {
    /// `<file>.lock` exists: another writer holds it, or one stopped while
    /// holding it. It's never waited on and never removed.
    Locked(PathBuf),
    /// The file doesn't parse as git config (git's exit 3).
    Invalid,
    /// The key has more than one value (git's exit 5).
    MultipleValues(String),
    /// A key git refuses (git's exit 1), or a value git can't be given.
    InvalidKey(String),
    /// A batch CAS update observed a key outside its expected `{old, new}` set.
    Diverged {
        key: String,
        actual: Option<String>,
    },
    Io(io::Error),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked(lock) => write!(
                f,
                "{} exists: another git or mdkg process is writing this config, or one stopped while writing it; remove the lock file once none is running",
                lock.display()
            ),
            // Config values may be sensitive: nothing echoes the file.
            Self::Invalid => f.write_str("the config file couldn't be parsed"),
            Self::MultipleValues(key) => write!(f, "{key} has multiple values"),
            Self::InvalidKey(why) => f.write_str(why),
            Self::Diverged { key, actual } => write!(
                f,
                "{key} changed concurrently to {actual:?} outside its expected migration values"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<io::Error> for WriteError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// `git config --file <file> <key> <value>`: `key` set to `value`, in
/// place where it's set once, otherwise appended to the key's section (a
/// new one at the end when there's none).
pub fn set(file: &Path, key: &str, value: &str) -> Result<(), WriteError> {
    if value.contains('\0') {
        return Err(WriteError::InvalidKey(format!(
            "the value for {key} holds a NUL, which git can't be given"
        )));
    }
    write(file, key, Some(value), false).map(drop)
}

/// `git config --file <file> --unset <key>`: `false` when the key isn't
/// set (git's exit 5), and nothing is written. A section left with no key
/// and no comment goes too, as git removes it.
pub fn unset(file: &Path, key: &str) -> Result<bool, WriteError> {
    write(file, key, None, false)
}

/// `git config --file <file> --unset-all <key>`: every value the key has
/// removed, each section left with no key and no comment with it, as git
/// removes them; `false` when the key isn't set (git's exit 5), and
/// nothing is written.
pub fn unset_all(file: &Path, key: &str) -> Result<bool, WriteError> {
    write(file, key, None, true)
}

/// Whether [`set`] of `key` would be refused for what the file holds
/// now: a key git refuses, a file git can't parse, or a key with several
/// values. Read without the lock, so a caller can check every write of a
/// sequence before making the first; the lock and the disk can still
/// refuse the write itself.
pub fn check_set(file: &Path, key: &str) -> Result<(), WriteError> {
    let parsed = Key::parse(key)?;
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let items = items(&bytes, &parsed)?;
    let values = items
        .iter()
        .filter(|item| matches!(item.kind, Kind::Entry { matches: true }))
        .count();
    if values > 1 {
        return Err(WriteError::MultipleValues(key.to_owned()));
    }
    Ok(())
}

/// One expected-value compare-and-swap config update for [`set_batch_cas`].
#[derive(Debug, Clone, Copy)]
pub struct ConfigUpdate<'a> {
    pub key: &'a str,
    pub expected_old: Option<&'a str>,
    pub new: &'a str,
}

/// Atomically verifies and applies a batch of config updates under a single
/// `<file>.lock` acquisition, publishing all changes in one atomic rename +
/// `sync_dir`. Every key must be single-valued (or absent) and currently equal
/// either `expected_old` or `Some(new)` (idempotent replay); otherwise the
/// lock is dropped and the file is left completely unchanged.
pub fn set_batch_cas(file: &Path, updates: &[ConfigUpdate<'_>]) -> Result<bool, WriteError> {
    if updates.is_empty() {
        return Ok(false);
    }
    let mut parsed_keys = Vec::with_capacity(updates.len());
    for u in updates {
        if u.new.contains('\0') {
            return Err(WriteError::InvalidKey(format!(
                "the value for {} holds a NUL, which git can't be given",
                u.key
            )));
        }
        parsed_keys.push(Key::parse(u.key)?);
    }
    let mut lock = crate::lockfile::acquire(file, true).map_err(|e| match e {
        crate::lockfile::Refused::Held(lock) => WriteError::Locked(lock),
        crate::lockfile::Refused::Io(e) => WriteError::Io(e),
    })?;
    let target = lock.resource_path();
    let (bytes, mode) = match std::fs::read(&target) {
        Ok(bytes) => (bytes, Some(std::fs::metadata(&target)?.permissions())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Vec::new(), None),
        Err(e) => return Err(e.into()),
    };
    let listed = super::listing(&bytes).map_err(|_| WriteError::Invalid)?;
    let mut current_map: std::collections::BTreeMap<String, Vec<Option<String>>> =
        std::collections::BTreeMap::new();
    for entry in listed.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let (k, v) = match entry.iter().position(|b| *b == b'\n') {
            Some(at) => (&entry[..at], Some(&entry[at + 1..])),
            None => (entry, None),
        };
        let Ok(k) = std::str::from_utf8(k) else {
            continue;
        };
        let v = v.map(|b| String::from_utf8_lossy(b).into_owned());
        current_map.entry(k.to_owned()).or_default().push(v);
    }
    let mut buf = bytes;
    let mut changed = false;
    for (u, parsed) in updates.iter().zip(&parsed_keys) {
        let canonical = format!(
            "{}.{}",
            parsed.base,
            std::str::from_utf8(&parsed.name).unwrap_or_default()
        );
        let vals = current_map.get(&canonical);
        if vals.is_some_and(|v| v.len() > 1) {
            return Err(WriteError::MultipleValues(u.key.to_owned()));
        }
        let actual = vals.and_then(|v| v.first()).and_then(Clone::clone);
        let matches_old = actual.as_deref() == u.expected_old;
        let matches_new = actual.as_deref() == Some(u.new);
        if !matches_old && !matches_new {
            return Err(WriteError::Diverged {
                key: u.key.to_owned(),
                actual,
            });
        }
        if !matches_new && let Some(next) = edit(&buf, parsed, Some(u.new), false)? {
            buf = next;
            changed = true;
        }
    }
    if !changed {
        // Still enforce parent dir sync barrier for crash-replay durability.
        drop(lock);
        mdkg_format::fs::sync_dir(folder_of(&target))?;
        return Ok(false);
    }
    if let Some(mode) = mode {
        lock.with_mut(|f| f.set_permissions(mode))?;
    }
    let path = crate::lockfile::install(lock, &buf)?;
    mdkg_format::fs::sync_dir(folder_of(&path))?;
    Ok(true)
}

/// `all`: every value of the key (git's `CONFIG_FLAGS_MULTI_REPLACE`),
/// where one value is all a plain write takes.
fn write(file: &Path, key: &str, value: Option<&str>, all: bool) -> Result<bool, WriteError> {
    let parsed = Key::parse(key)?;
    // The file is read under its lock, as git reads it.
    let mut lock = crate::lockfile::acquire(file, true).map_err(|e| match e {
        crate::lockfile::Refused::Held(lock) => WriteError::Locked(lock),
        crate::lockfile::Refused::Io(e) => WriteError::Io(e),
    })?;
    let target = lock.resource_path();
    let (bytes, mode) = match std::fs::read(&target) {
        Ok(bytes) => (bytes, Some(std::fs::metadata(&target)?.permissions())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Vec::new(), None),
        Err(e) => return Err(e.into()),
    };
    // A refusal drops the lock, which removes it.
    let Some(new) = edit(&bytes, &parsed, value, all)? else {
        return Ok(false);
    };
    // git gives the new file the old one's mode.
    if let Some(mode) = mode {
        lock.with_mut(|f| f.set_permissions(mode))?;
    }
    let path = crate::lockfile::install(lock, &new)?;
    mdkg_format::fs::sync_dir(folder_of(&path))?;
    Ok(true)
}

/// The folder holding `file`: `.` for a bare name such as `config`.
fn folder_of(file: &Path) -> &Path {
    match file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// A key split as git splits it: the section up to the first dot, the
/// variable after the last, the subsection between.
struct Key<'a> {
    whole: &'a str,
    section: &'a str,
    sub: Option<&'a str>,
    var: &'a str,
    /// git's canonical section (`store->key` up to `baselen`): the
    /// section lowercased, then a dot and the subsection as given.
    base: String,
    /// The variable lowercased.
    name: Vec<u8>,
}

impl<'a> Key<'a> {
    /// git's `git_config_parse_key` rules.
    fn parse(whole: &'a str) -> Result<Self, WriteError> {
        let invalid = |why: &str| WriteError::InvalidKey(format!("invalid key {whole:?}: {why}"));
        let (Some(first), Some(last)) = (whole.find('.'), whole.rfind('.')) else {
            return Err(invalid("it has no section"));
        };
        let (section, var) = (&whole[..first], &whole[last + 1..]);
        let sub = (first != last).then(|| &whole[first + 1..last]);
        if section.is_empty() || !section.bytes().all(keychar) {
            return Err(invalid("bad section name"));
        }
        if !var.bytes().next().is_some_and(|c| c.is_ascii_alphabetic()) || !var.bytes().all(keychar)
        {
            return Err(invalid("bad variable name"));
        }
        if sub.is_some_and(|s| s.contains(['\n', '\0'])) {
            return Err(invalid("a newline in the subsection"));
        }
        let mut base = section.to_ascii_lowercase();
        if let Some(sub) = sub {
            base.push('.');
            base.push_str(sub);
        }
        Ok(Self {
            whole,
            section,
            sub,
            var,
            base,
            name: var.to_ascii_lowercase().into_bytes(),
        })
    }
}

/// One of git's config parse events (`enum config_event_t`), with the
/// offsets git gives it: a section header from its `[`, an entry from its
/// name through the line ending after its value (a comment on its line
/// included), a comment from its `#` or `;`, and white space. Each event
/// begins where the one before it ends.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// `keys`: the header names the key's section (`is_keys_section`).
    Header {
        keys: bool,
    },
    /// `matches`: the key itself.
    Entry {
        matches: bool,
    },
    Comment,
    Space,
}

#[derive(Clone, Copy, Debug)]
struct Item {
    kind: Kind,
    begin: usize,
    end: usize,
}

/// git's `get_next_char`: `\r\n` read as one newline, and a newline at
/// the end of the input, where `eof` is set.
struct Source<'a> {
    bytes: &'a [u8],
    pos: usize,
    eof: bool,
}

impl Source<'_> {
    fn next(&mut self) -> u8 {
        let Some(&c) = self.bytes.get(self.pos) else {
            self.eof = true;
            return b'\n';
        };
        self.pos += 1;
        if c == b'\r' && self.bytes.get(self.pos) == Some(&b'\n') {
            self.pos += 1;
            return b'\n';
        }
        c
    }
}

/// git's `isspace` (`GIT_SPACE`).
fn space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// git's `iskeychar`.
fn keychar(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-'
}

/// The events read so far, and the one begun last (`previous_type` and
/// `previous_offset`), which the next ends.
struct Events {
    items: Vec<Item>,
    open: Option<Item>,
}

impl Events {
    /// git's `do_event`: `kind` begins one character back, as that
    /// character has been read (`None`: the end, at the end). A run of
    /// white space is one event.
    fn begin(&mut self, src: &Source<'_>, kind: Option<Kind>) {
        let open_space = matches!(self.open.map(|item| item.kind), Some(Kind::Space));
        if open_space && matches!(kind, Some(Kind::Space)) {
            return;
        }
        let at = if kind.is_some() { src.pos - 1 } else { src.pos };
        if let Some(mut item) = self.open.take() {
            item.end = at;
            self.items.push(item);
        }
        self.open = kind.map(|kind| Item {
            kind,
            begin: at,
            end: at,
        });
    }

    /// What the store records for the event begun last.
    fn mark(&mut self, kind: Kind) {
        if let Some(item) = &mut self.open {
            item.kind = kind;
        }
    }
}

/// The events git's parser (`git_parse_source`) reports for `bytes`, or
/// `Invalid` wherever it refuses the file: the same refusals, so nothing
/// git wouldn't write is written.
fn items(bytes: &[u8], key: &Key<'_>) -> Result<Vec<Item>, WriteError> {
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let mut src = Source {
        bytes,
        pos: 0,
        eof: false,
    };
    let mut events = Events {
        items: Vec::new(),
        open: None,
    };
    let base = key.base.as_bytes();
    // The header read last (`cs->var` up to `baselen`), whether it names
    // the key's section (`is_keys_section`), whether the key was seen.
    let mut header = Vec::new();
    let mut is_keys = false;
    let mut key_seen = false;
    let mut bom = 0;
    let mut comment = false;
    loop {
        let c = src.next();
        if bom < BOM.len() {
            if c == BOM[bom] {
                bom += 1;
                continue;
            }
            // A partial byte order mark isn't tolerated.
            if bom > 0 {
                return Err(WriteError::Invalid);
            }
            bom = BOM.len();
        }
        if c == b'\n' {
            if src.eof {
                events.begin(&src, None);
                return Ok(events.items);
            }
            events.begin(&src, Some(Kind::Space));
            comment = false;
        } else if comment {
            // The rest of a comment's line is the comment's.
        } else if space(c) {
            events.begin(&src, Some(Kind::Space));
        } else if c == b'#' || c == b';' {
            events.begin(&src, Some(Kind::Comment));
            comment = true;
        } else if c == b'[' {
            events.begin(&src, Some(Kind::Header { keys: false }));
            header.clear();
            let quoted = base_var(&mut src, &mut header).ok_or(WriteError::Invalid)?;
            if header.is_empty() {
                return Err(WriteError::Invalid);
            }
            // `store_aux_event`: a dotted or plain header names the key's
            // section in any case, a quoted subsection only exactly.
            is_keys = if quoted {
                header == base
            } else {
                header.eq_ignore_ascii_case(base)
            };
            events.mark(Kind::Header { keys: is_keys });
        } else if c.is_ascii_alphabetic() {
            events.begin(&src, Some(Kind::Entry { matches: false }));
            let mut name = vec![c.to_ascii_lowercase()];
            value(&mut src, &mut name).ok_or(WriteError::Invalid)?;
            // `store_aux`: the first match only in one of the key's
            // sections, any after it by its full name.
            let matches = (key_seen || is_keys) && header == base && name == key.name;
            key_seen |= matches;
            events.mark(Kind::Entry { matches });
        } else {
            return Err(WriteError::Invalid);
        }
    }
}

/// git's `get_base_var` and `get_extended_base_var`: the header's name,
/// lowercased, and its quoted subsection after a dot; whether it was
/// quoted. `None` where git refuses it.
fn base_var(src: &mut Source<'_>, name: &mut Vec<u8>) -> Option<bool> {
    loop {
        let mut c = src.next();
        if src.eof {
            return None;
        }
        if c == b']' {
            return Some(false);
        }
        if space(c) {
            loop {
                if c == b'\n' {
                    return None;
                }
                c = src.next();
                if !space(c) {
                    break;
                }
            }
            if c != b'"' {
                return None;
            }
            name.push(b'.');
            loop {
                let mut c = src.next();
                if c == b'\n' {
                    return None;
                }
                if c == b'"' {
                    break;
                }
                if c == b'\\' {
                    c = src.next();
                    if c == b'\n' {
                        return None;
                    }
                }
                name.push(c);
            }
            return (src.next() == b']').then_some(true);
        }
        if !keychar(c) && c != b'.' {
            return None;
        }
        name.push(c.to_ascii_lowercase());
    }
}

/// git's `get_value` and `parse_value`, to the end of the entry's line:
/// the rest of its name (lowercased) is added to `name`. `None` where git
/// refuses it: a name followed by anything but `=` or the line's end, an
/// unknown escape, a quote left open.
fn value(src: &mut Source<'_>, name: &mut Vec<u8>) -> Option<()> {
    let mut c;
    loop {
        c = src.next();
        if src.eof || !keychar(c) {
            break;
        }
        name.push(c.to_ascii_lowercase());
    }
    while c == b' ' || c == b'\t' {
        c = src.next();
    }
    if c == b'\n' {
        return Some(());
    }
    if c != b'=' {
        return None;
    }
    let (mut quote, mut comment) = (false, false);
    loop {
        let c = src.next();
        if c == b'\n' {
            return (!quote).then_some(());
        }
        if comment || (space(c) && !quote) {
            continue;
        }
        if !quote && (c == b';' || c == b'#') {
            comment = true;
            continue;
        }
        if c == b'\\' {
            match src.next() {
                b'\n' | b't' | b'b' | b'n' | b'\\' | b'"' => continue,
                _ => return None,
            }
        }
        if c == b'"' {
            quote = !quote;
        }
    }
}

/// `bytes` with `key` set to `value` (or unset, for `None`; every value
/// of it with `all`), as git's `git_config_set_multivar_in_file_gently`
/// splices it: `None` when there's nothing to unset.
fn edit(
    bytes: &[u8],
    key: &Key<'_>,
    value: Option<&str>,
    all: bool,
) -> Result<Option<Vec<u8>>, WriteError> {
    let items = items(bytes, key)?;
    let matched: Vec<usize> = (0..items.len())
        .filter(|&i| matches!(items[i].kind, Kind::Entry { matches: true }))
        .collect();
    if matched.len() > 1 && !all {
        return Err(WriteError::MultipleValues(key.whole.to_owned()));
    }
    if value.is_none() && !matched.is_empty() {
        return Ok(Some(remove(bytes, &items, &matched)));
    }
    let mut section_seen = false;
    let (copy_end, replace_end) = match (matched.first(), value) {
        (None, None) => return Ok(None),
        (None, Some(_)) => {
            // After the last entry of the key's last section, or its
            // header when it has none; at the end with no such section.
            let mut seen = None;
            let mut in_keys = false;
            for (i, item) in items.iter().enumerate() {
                match item.kind {
                    Kind::Header { keys } => {
                        in_keys = keys;
                        if keys {
                            seen = Some(i);
                            section_seen = true;
                        }
                    }
                    Kind::Entry { .. } if in_keys => seen = Some(i),
                    _ => {}
                }
            }
            // With no such section, after the last event (`seen[0]` is
            // `parsed_nr - 1`).
            let mut end = seen
                .or(items.len().checked_sub(1))
                .map_or(0, |i| items[i].end);
            // A header's own line ending is copied with it.
            if end > 0 && end < bytes.len() && bytes[end - 1] != b'\n' && bytes[end] == b'\n' {
                end += 1;
            }
            (end, end)
        }
        (Some(&m), _) => {
            let (mut begin, end) = (items[m].begin, items[m].end);
            // The white space before it on its line goes too.
            while begin > 0 && matches!(bytes[begin - 1], b' ' | b'\t' | b'\r') {
                begin -= 1;
            }
            section_seen = true;
            (begin, end)
        }
    };
    let mut out = Vec::with_capacity(bytes.len() + 64);
    if copy_end > 0 {
        out.extend_from_slice(&bytes[..copy_end]);
        if bytes[copy_end - 1] != b'\n' {
            out.push(b'\n');
        }
    }
    if let Some(value) = value {
        if !section_seen {
            write_section(&mut out, key);
        }
        write_pair(&mut out, key.var, value);
    }
    out.extend_from_slice(&bytes[replace_end..]);
    Ok(Some(out))
}

/// `bytes` with each `matched` entry removed, as git's splice loop removes
/// them for an unset: each with the white space before it on its line,
/// or with its whole section where [`whole_section`] says so, and a line
/// end added after copied text that has none.
fn remove(bytes: &[u8], items: &[Item], matched: &[usize]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let (mut copy_begin, mut at) = (0, 0);
    while at < matched.len() {
        let m = matched[at];
        let (mut copy_end, replace_end) = match whole_section(items, matched, at) {
            Some((begin, end, last)) => {
                at = last;
                (begin, end)
            }
            None => (items[m].begin, items[m].end),
        };
        while copy_end > 0 && matches!(bytes[copy_end - 1], b' ' | b'\t' | b'\r') {
            copy_end -= 1;
        }
        if copy_end > copy_begin {
            out.extend_from_slice(&bytes[copy_begin..copy_end]);
            if bytes[copy_end - 1] != b'\n' {
                out.push(b'\n');
            }
        }
        copy_begin = replace_end;
        at += 1;
    }
    out.extend_from_slice(&bytes[copy_begin.min(bytes.len())..]);
    out
}

/// git's `maybe_remove_section`: the range of the whole section when the
/// entry `matched[at]` is its first entry, every entry after it in the
/// section is a later match, and no comment sits in it: before its header
/// (back to the entry or other section before it) or after it (up to the
/// next other section), and the index of the last match it takes.
/// Consecutive headers of the section count as one.
fn whole_section(items: &[Item], matched: &[usize], at: usize) -> Option<(usize, usize, usize)> {
    let m = matched[at];
    let mut section_seen = false;
    let mut i = m;
    while i > 0 {
        match items[i - 1].kind {
            Kind::Comment => return None,
            Kind::Entry { .. } if !section_seen => return None,
            Kind::Entry { .. } | Kind::Header { keys: false } => break,
            Kind::Header { keys: true } => section_seen = true,
            Kind::Space => {}
        }
        i -= 1;
    }
    let begin = items[i].begin;
    let (mut j, mut last) = (m + 1, at);
    while j < items.len() {
        match items[j].kind {
            Kind::Comment => return None,
            // A later match in the section goes with it.
            Kind::Entry { .. } if matched.get(last + 1) == Some(&j) => last += 1,
            Kind::Entry { .. } => return None,
            Kind::Header { keys: false } => break,
            Kind::Header { keys: true } | Kind::Space => {}
        }
        j += 1;
    }
    let end = match items.get(j) {
        Some(next) => next.begin,
        None => items[items.len() - 1].end,
    };
    Some((begin, end, last))
}

/// git's `store_create_section`: the header for the key's section, as the
/// key spells it.
fn write_section(out: &mut Vec<u8>, key: &Key<'_>) {
    out.push(b'[');
    out.extend_from_slice(key.section.as_bytes());
    if let Some(sub) = key.sub {
        out.extend_from_slice(b" \"");
        for c in sub.bytes() {
            if c == b'"' || c == b'\\' {
                out.push(b'\\');
            }
            out.push(c);
        }
        out.push(b'"');
    }
    out.extend_from_slice(b"]\n");
}

/// git's `write_pair`: a tab, the variable as the key spells it, ` = `
/// and the value, quoted when it begins or ends with a space or holds a
/// comment character or a carriage return, with newlines, tabs, quotes
/// and backslashes escaped.
fn write_pair(out: &mut Vec<u8>, var: &str, value: &str) {
    let v = value.as_bytes();
    let quote = v.first() == Some(&b' ')
        || v.last() == Some(&b' ')
        || v.iter().any(|c| matches!(c, b';' | b'#' | b'\r'));
    out.push(b'\t');
    out.extend_from_slice(var.as_bytes());
    out.extend_from_slice(b" = ");
    if quote {
        out.push(b'"');
    }
    for &c in v {
        match c {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', c]),
            _ => out.push(c),
        }
    }
    if quote {
        out.push(b'"');
    }
    out.push(b'\n');
}
