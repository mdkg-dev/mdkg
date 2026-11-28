//! The source lock, `.mdkg/sources.json`: one committed file naming every
//! source a node may point at (`x-mdkg.source.name`), each pinned to one
//! full commit. Format document §8.1, "The source lock".
//!
//! ```json
//! {
//!   "sources": {
//!     "guides": {
//!       "commit": "<40 or 64 lowercase hex>",
//!       "kind": "git",
//!       "url": "git+file:///srv/guides"
//!     }
//!   },
//!   "v": 1
//! }
//! ```
//!
//! - A row's `url` is `git+file://` and an absolute path, `git+https://`
//!   or `git+ssh://` ([`Lock::set`]); [`normalise_url`] turns the forms
//!   people paste (a GitHub web URL, scp-style `git@host:owner/repo`) into
//!   one of these. An optional `ref` names the branch or tag `source
//!   outdated` and `source update` follow (default the remote's `HEAD`).
//! - Two revisions of one repository are two source names.
//! - `.` names this repository and is never a row: it's read at the
//!   checkout's own commit.
//! - A section or a field this build doesn't know is kept as it is, so a
//!   newer writer's rows survive an older one's rewrite.
//! - The writer is stable: keys sorted at every level, two-space indents,
//!   one trailing newline. Two edits to different sources touch different
//!   lines.
//!
//! Reading the lock never touches the network or starts a process.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value};

/// The lock's path, relative to the graph root.
pub const PATH: &str = ".mdkg/sources.json";
/// The lock format this build reads and writes.
pub const VERSION: u64 = 1;
/// The source name for this repository, which takes no row.
pub const THIS: &str = ".";
/// The largest lock read.
pub const MAX_BYTES: u64 = 4 << 20;
/// The longest source name.
pub const MAX_NAME: usize = 64;

/// What a source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A git repository, read at the row's commit.
    Git,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "git" => Some(Self::Git),
            _ => None,
        }
    }
}

/// One source's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Where the source is: `git+file:///<absolute path>`,
    /// `git+https://<host>/<path>` or `git+ssh://[<user>@]<host>/<path>`.
    pub url: String,
    /// The full commit it's pinned to.
    pub commit: String,
    pub kind: Kind,
    /// Fields this build doesn't know, kept as they are.
    pub extra: BTreeMap<String, Value>,
}

impl Entry {
    pub fn git(url: impl Into<String>, commit: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            commit: commit.into(),
            kind: Kind::Git,
            extra: BTreeMap::new(),
        }
    }

    /// The local folder a `git+file://` URL names, or `None` for any other
    /// URL.
    pub fn file_path(&self) -> Option<&str> {
        file_url_path(&self.url)
    }

    /// The location git fetches from: a `git+file://` URL's path, or the
    /// URL without its `git+`. `None` for a URL [`Lock::set`] refuses.
    pub fn fetch_url(&self) -> Option<&str> {
        if let Some(path) = self.file_path() {
            return Some(path);
        }
        remote_url(&self.url).then(|| &self.url["git+".len()..])
    }

    /// The row's `ref`: the branch or tag `outdated` and `update` follow.
    /// `None` when the row has none (the remote's `HEAD`).
    pub fn tracked_ref(&self) -> Option<&str> {
        self.extra.get(REF).and_then(Value::as_str)
    }

    /// Sets or clears the row's `ref`.
    pub fn set_ref(&mut self, name: Option<&str>) {
        match name {
            Some(name) => {
                self.extra.insert(REF.into(), Value::String(name.into()));
            }
            None => {
                self.extra.remove(REF);
            }
        }
    }
}

/// The row field naming the ref a source follows.
const REF: &str = "ref";

/// The lock.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lock {
    pub sources: BTreeMap<String, Entry>,
    /// Top-level sections this build doesn't know, kept as they are.
    pub other: BTreeMap<String, Value>,
}

/// Why a lock can't be read, or a row can't be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockError(pub String);

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockError {}

fn error(message: impl Into<String>) -> LockError {
    LockError(message.into())
}

impl Lock {
    /// Reads a lock's bytes. Refused: anything over [`MAX_BYTES`], JSON
    /// that isn't an object, a `v` other than [`VERSION`], and a row that
    /// [`Lock::set`] would refuse.
    pub fn parse(bytes: &[u8]) -> Result<Self, LockError> {
        if bytes.len() as u64 > MAX_BYTES {
            return Err(error(format!(
                "{PATH} is over the {} MiB limit",
                MAX_BYTES >> 20
            )));
        }
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| error(format!("{PATH}: {e}")))?;
        let Value::Object(mut top) = value else {
            return Err(error(format!("{PATH} must be a JSON object")));
        };
        match top.remove("v").and_then(|v| v.as_u64()) {
            Some(VERSION) => {}
            Some(v) => {
                return Err(error(format!(
                    "{PATH} is lock version {v}; this build reads version {VERSION}"
                )));
            }
            None => return Err(error(format!("{PATH} needs \"v\": {VERSION}"))),
        }
        let mut lock = Lock::default();
        match top.remove("sources") {
            None => {}
            Some(Value::Object(rows)) => {
                for (name, row) in rows {
                    let entry = parse_entry(&name, row)?;
                    lock.set(&name, entry)?;
                }
            }
            Some(_) => return Err(error(format!("{PATH}: \"sources\" must be an object"))),
        }
        lock.other = top.into_iter().collect();
        Ok(lock)
    }

    /// The lock's bytes, as the stable writer writes them.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut top = Map::new();
        for (key, value) in &self.other {
            top.insert(key.clone(), value.clone());
        }
        let mut rows = Map::new();
        for (name, entry) in &self.sources {
            let mut row = Map::new();
            for (key, value) in &entry.extra {
                row.insert(key.clone(), value.clone());
            }
            row.insert("url".into(), Value::String(entry.url.clone()));
            row.insert("commit".into(), Value::String(entry.commit.clone()));
            row.insert("kind".into(), Value::String(entry.kind.as_str().into()));
            rows.insert(name.clone(), Value::Object(row));
        }
        top.insert("sources".into(), Value::Object(rows));
        top.insert("v".into(), Value::from(VERSION));
        let mut text = serde_json::to_string_pretty(&sorted(Value::Object(top)))
            .expect("a JSON value always serializes");
        text.push('\n');
        text.into_bytes()
    }

    /// A source's row.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.sources.get(name)
    }

    /// Adds or replaces a source's row. Refused: a name that isn't
    /// [`valid_name`], a commit that isn't 40 or 64 lowercase hex, a URL
    /// that isn't `git+file://` and an absolute path or a `git+https://`
    /// or `git+ssh://` URL [`remote_url`] takes, or a `ref` that isn't a
    /// string [`valid_ref`] takes.
    pub fn set(&mut self, name: &str, entry: Entry) -> Result<Option<Entry>, LockError> {
        if !valid_name(name) {
            return Err(error(format!(
                "{name:?} isn't a source name: 1 to {MAX_NAME} of a-z, 0-9, '.', '_' and '-', starting with a letter or digit"
            )));
        }
        if !full_commit(&entry.commit) {
            return Err(error(format!(
                "source {name}: commit {:?} must be a full commit, 40 or 64 lowercase hex",
                entry.commit
            )));
        }
        if entry.fetch_url().is_none() {
            return Err(error(format!(
                "source {name}: url {:?} must be git+file:// and an absolute path, or git+https:// or git+ssh:// with a host and a path, and no password",
                shown_url(&entry.url)
            )));
        }
        if let Some(r) = entry.extra.get(REF)
            && !r.as_str().is_some_and(valid_ref)
        {
            return Err(error(format!(
                "source {name}: ref {r} must be a branch or tag name, such as \"main\" or \"refs/tags/v1\""
            )));
        }
        Ok(self.sources.insert(name.to_string(), entry))
    }

    /// Removes a source's row.
    pub fn remove(&mut self, name: &str) -> Option<Entry> {
        self.sources.remove(name)
    }
}

fn parse_entry(name: &str, row: Value) -> Result<Entry, LockError> {
    let Value::Object(mut row) = row else {
        return Err(error(format!("source {name}: its row must be an object")));
    };
    let mut text = |key: &str| match row.remove(key) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(error(format!("source {name}: \"{key}\" must be a string"))),
    };
    let url = text("url")?;
    let commit = text("commit")?;
    let kind = text("kind")?;
    let kind = Kind::parse(&kind).ok_or_else(|| {
        error(format!(
            "source {name}: kind {kind:?} isn't known (\"git\")"
        ))
    })?;
    Ok(Entry {
        url,
        commit,
        kind,
        extra: row.into_iter().collect(),
    })
}

/// Whether `name` can name a source: 1 to [`MAX_NAME`] bytes of `a-z`,
/// `0-9`, `.`, `_` and `-`, starting with a letter or digit. [`THIS`] isn't
/// one.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// Whether `commit` is a full commit id: 40 (SHA-1) or 64 (SHA-256)
/// lowercase hex.
pub fn full_commit(commit: &str) -> bool {
    (commit.len() == 40 || commit.len() == 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The absolute path a `git+file://` URL names: `git+file:///srv/x` is
/// `/srv/x`. `None` for another scheme, a host, a relative path, or a
/// path with a NUL, a backslash, or an empty, `.` or `..` part.
pub fn file_url_path(url: &str) -> Option<&str> {
    let path = url.strip_prefix("git+file://")?;
    let rest = path.strip_prefix('/')?;
    let plain = !path.contains(['\0', '\\'])
        && (rest.is_empty()
            || rest
                .trim_end_matches('/')
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != ".."));
    plain.then_some(path)
}

/// Whether `url` is a remote URL a row may hold: `git+https://<host>/<path>`
/// with no user or password, or `git+ssh://[<user>@]<host>[:<port>]/<path>`.
/// The host is letters, digits, `.` and `-`, not starting with `-` (no
/// option reaches ssh); the path starts with `/`, has a part beyond it,
/// and no `.`/`..` part. Nothing in the URL is a space, a control
/// character, a backslash, `?` or `#`.
pub fn remote_url(url: &str) -> bool {
    let (rest, ssh) = if let Some(rest) = url.strip_prefix("git+https://") {
        (rest, false)
    } else if let Some(rest) = url.strip_prefix("git+ssh://") {
        (rest, true)
    } else {
        return false;
    };
    if url
        .bytes()
        .any(|b| b <= b' ' || b == 0x7f || matches!(b, b'\\' | b'?' | b'#'))
    {
        return false;
    }
    let Some(slash) = rest.find('/') else {
        return false;
    };
    let (authority, path) = rest.split_at(slash);
    let host_port = match authority.rsplit_once('@') {
        Some((user, host)) => {
            let plain_user = ssh
                && !user.is_empty()
                && user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                && !user.starts_with('-');
            if !plain_user {
                return false;
            }
            host
        }
        None => authority,
    };
    let host = match host_port.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            host
        }
        None => host_port,
    };
    let plain_host = !host.is_empty()
        && !host.starts_with(['-', '.'])
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    let parts: Vec<&str> = path[1..].trim_end_matches('/').split('/').collect();
    let plain_path = parts
        .iter()
        .all(|p| !p.is_empty() && *p != "." && *p != "..");
    plain_host && plain_path
}

/// Whether `name` can be a row's `ref`: a branch or tag name git would take
/// (`main`, `release/1.2`, `refs/tags/v1`), 1 to 255 bytes of letters,
/// digits and `/._-`, not starting with `-`, `/` or `.`, with no empty part,
/// no `..`, and no part ending in `.lock`. `HEAD` is the remote's default
/// and takes no `ref`.
pub fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "HEAD"
        && !name.starts_with(['-', '/', '.'])
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
        && name
            .split('/')
            .all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with(".lock"))
}

/// A URL as a row holds it, from the forms people paste, and the `ref` a
/// GitHub web URL names (`/tree/<ref>`), if any:
///
/// - `git+file://`, `git+https://` and `git+ssh://` URLs, as they are;
/// - a GitHub web URL, `https://github.com/<owner>/<repo>` with an
///   optional `.git`, trailing `/` or `/tree/<ref>`, as
///   `git+https://github.com/<owner>/<repo>.git`;
/// - scp-style `<user>@<host>:<path>` as `git+ssh://<user>@<host>/<path>`.
///
/// Refused: any other `https://` or `http://` URL (fetching plain files
/// over HTTPS isn't a source; a git repository over https is written
/// `git+https://`), and anything [`Lock::set`] would refuse. An absolute
/// path is the caller's to make `git+file://`, since it's canonicalised on
/// this machine.
pub fn normalise_url(input: &str) -> Result<(String, Option<String>), LockError> {
    let shown = shown_url(input);
    if input.starts_with("git+file://") {
        return match file_url_path(input) {
            Some(_) => Ok((input.to_string(), None)),
            None => Err(error(format!(
                "{shown:?}: a git+file:// URL names an absolute path with plain parts, and no host"
            ))),
        };
    }
    if input.starts_with("git+") {
        return if remote_url(input) {
            Ok((input.to_string(), None))
        } else {
            Err(error(format!(
                "{shown:?} isn't a source URL: git+https://<host>/<path> or git+ssh://[<user>@]<host>/<path>, with no password"
            )))
        };
    }
    if let Some(rest) = input
        .strip_prefix("https://github.com/")
        .or_else(|| input.strip_prefix("https://www.github.com/"))
    {
        let mut parts = rest.trim_end_matches('/').splitn(3, '/');
        let owner = parts.next().unwrap_or_default();
        let repo = parts.next().unwrap_or_default();
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        let tracked = match parts.next() {
            None => None,
            Some(tail) => match tail.strip_prefix("tree/") {
                Some(r) if valid_ref(r) => Some(r.to_string()),
                _ => {
                    return Err(error(format!(
                        "{shown:?}: a GitHub URL names a repository, optionally with /tree/<branch or tag>"
                    )));
                }
            },
        };
        let url = format!("git+https://github.com/{owner}/{repo}.git");
        if owner.is_empty() || repo.is_empty() || !remote_url(&url) {
            return Err(error(format!(
                "{shown:?}: a GitHub URL is https://github.com/<owner>/<repo>"
            )));
        }
        return Ok((url, tracked));
    }
    if input.starts_with("https://") || input.starts_with("http://") {
        return Err(error(format!(
            "{shown:?}: a source is a git repository, never plain files over HTTPS; for a git repository served over https, write git+https://"
        )));
    }
    if !input.contains("://")
        && let Some((authority, path)) = input.split_once(':')
        && authority.contains('@')
        && !path.starts_with('/')
    {
        let url = format!("git+ssh://{authority}/{path}");
        if remote_url(&url) {
            return Ok((url, None));
        }
    }
    Err(error(format!(
        "{shown:?} isn't a source URL: git+file://, git+https:// or git+ssh://, a GitHub URL, or <user>@<host>:<path>"
    )))
}

/// `url` as an error may show it: anything before an `@` in its
/// authority (a user, and a password above all) is replaced by `***`, as
/// git redacts a URL's user info, so no rejected URL echoes a credential.
/// An scp-style `<user>@<host>:<path>` is shown the same way. A URL with
/// no `@` before its path is shown as it is.
pub fn shown_url(url: &str) -> String {
    let (scheme, rest) = match url.find("://") {
        Some(i) => url.split_at(i + 3),
        None => ("", url),
    };
    // The authority runs to the path; for scp form (no scheme), to the
    // first '/', so `<user>@<host>:<owner>/<repo>` keeps only its host on.
    let end = if scheme.is_empty() {
        rest.find('/').unwrap_or(rest.len())
    } else {
        rest.find(['/', '?', '#']).unwrap_or(rest.len())
    };
    match rest[..end].rfind('@') {
        Some(at) => format!("{scheme}***{}", &rest[at..]),
        None => url.to_string(),
    }
}

/// `value` with every object's keys sorted.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut pairs: Vec<(String, Value)> = map.into_iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(pairs.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA1: &str = "a5539b15a3d56e04992565aafee2b37051329ce3";

    #[test]
    fn round_trips_through_the_stable_writer() {
        let mut lock = Lock::default();
        lock.set("zeta", Entry::git("git+file:///srv/zeta", SHA1))
            .expect("set");
        lock.set("alpha", Entry::git("git+file:///srv/alpha", "a".repeat(64)))
            .expect("set");
        let bytes = lock.to_bytes();
        let text = String::from_utf8(bytes.clone()).expect("utf-8");
        assert_eq!(
            text,
            format!(
                "{{\n  \"sources\": {{\n    \"alpha\": {{\n      \"commit\": \"{}\",\n      \"kind\": \"git\",\n      \"url\": \"git+file:///srv/alpha\"\n    }},\n    \"zeta\": {{\n      \"commit\": \"{SHA1}\",\n      \"kind\": \"git\",\n      \"url\": \"git+file:///srv/zeta\"\n    }}\n  }},\n  \"v\": 1\n}}\n",
                "a".repeat(64)
            )
        );
        assert_eq!(Lock::parse(&bytes).expect("parse"), lock);
    }

    #[test]
    fn unknown_sections_and_fields_are_kept() {
        let text = format!(
            r#"{{"v":1,"skills":{{"b":1,"a":[{{"y":1,"x":2}}]}},"sources":{{"s":{{"url":"git+file:///s","commit":"{SHA1}","kind":"git","ref":"main"}}}}}}"#
        );
        let lock = Lock::parse(text.as_bytes()).expect("parse");
        assert_eq!(lock.get("s").expect("row").extra["ref"], "main");
        let again = Lock::parse(&lock.to_bytes()).expect("reparse");
        assert_eq!(again, lock);
        let written = String::from_utf8(lock.to_bytes()).expect("utf-8");
        assert!(written.contains("\"skills\": {\n    \"a\": [\n      {\n        \"x\": 2,"));
        assert!(written.contains("\"ref\": \"main\",\n      \"url\""));
    }

    #[test]
    fn a_missing_sources_section_is_empty() {
        let lock = Lock::parse(br#"{"v":1}"#).expect("parse");
        assert!(lock.sources.is_empty());
    }

    #[test]
    fn bad_locks_are_refused() {
        let row = |name: &str, url: &str, commit: &str, kind: &str| {
            format!(
                r#"{{"v":1,"sources":{{"{name}":{{"url":"{url}","commit":"{commit}","kind":"{kind}"}}}}}}"#
            )
        };
        let bad = [
            "[]".to_string(),
            "{}".to_string(),
            r#"{"v":2}"#.to_string(),
            r#"{"v":1,"sources":[]}"#.to_string(),
            row(".", "git+file:///s", SHA1, "git"),
            row("Caps", "git+file:///s", SHA1, "git"),
            row("-x", "git+file:///s", SHA1, "git"),
            row("s", "git+file:///s", &SHA1[..39], "git"),
            row("s", "git+file:///s", &SHA1.to_uppercase(), "git"),
            row("s", "git+file:///s", SHA1, "tarball"),
            row("s", "https://example.com/s.git", SHA1, "git"),
            row(
                "s",
                concat!("git+https://u:", "p@example.com/s.git"),
                SHA1,
                "git",
            ),
            row("s", "git+https://u@example.com/s.git", SHA1, "git"),
            row("s", "git+ssh://-oProxyCommand=x/s", SHA1, "git"),
            row("s", "git+ssh://git@host", SHA1, "git"),
            row("s", "git+https://host/a/../b", SHA1, "git"),
            row("s", "git+https://host/a?b", SHA1, "git"),
            row("s", "git+http://host/s.git", SHA1, "git"),
            row("s", "git+file://host/s", SHA1, "git"),
            row("s", "git+file://relative", SHA1, "git"),
            row("s", "git+file:///a/../b", SHA1, "git"),
        ];
        for text in bad {
            assert!(Lock::parse(text.as_bytes()).is_err(), "{text}");
        }
        let mut big = br#"{"v":1,"x":""#.to_vec();
        big.resize(MAX_BYTES as usize + 1, b'a');
        assert!(Lock::parse(&big).is_err());
    }

    #[test]
    fn remote_rows_and_their_refs() {
        let mut lock = Lock::default();
        let mut entry = Entry::git("git+ssh://git@example.com:2222/team/guides.git", SHA1);
        entry.set_ref(Some("release/1.2"));
        lock.set("g", entry.clone()).expect("set");
        assert_eq!(entry.tracked_ref(), Some("release/1.2"));
        assert_eq!(
            entry.fetch_url(),
            Some("ssh://git@example.com:2222/team/guides.git")
        );
        assert_eq!(Lock::parse(&lock.to_bytes()).expect("parse"), lock);
        let https = Entry::git("git+https://example.com/guides.git", SHA1);
        assert_eq!(https.fetch_url(), Some("https://example.com/guides.git"));
        assert_eq!(
            Entry::git("git+file:///srv/g", SHA1).fetch_url(),
            Some("/srv/g")
        );
        for bad in [
            "", "HEAD", "-x", "a..b", "/a", "a//b", "a.lock", ".a", "a b", "a:b",
        ] {
            let mut e = Entry::git("git+https://example.com/g.git", SHA1);
            e.set_ref(Some(bad));
            assert!(Lock::default().set("g", e).is_err(), "{bad:?}");
        }
        let mut e = Entry::git("git+https://example.com/g.git", SHA1);
        e.extra.insert("ref".into(), Value::from(3));
        assert!(Lock::default().set("g", e).is_err());
    }

    #[test]
    fn pasted_urls_normalise_to_git_sources() {
        let ok = |input: &str, url: &str, r: Option<&str>| {
            assert_eq!(
                normalise_url(input).expect(input),
                (url.to_string(), r.map(String::from)),
                "{input}"
            );
        };
        let gh = "git+https://github.com/owner/repo.git";
        ok("https://github.com/owner/repo", gh, None);
        ok("https://github.com/owner/repo.git", gh, None);
        ok("https://github.com/owner/repo/", gh, None);
        ok("https://github.com/owner/repo/tree/v1.2", gh, Some("v1.2"));
        ok(
            "https://github.com/owner/repo/tree/release/2",
            gh,
            Some("release/2"),
        );
        ok(
            "git@github.com:owner/repo.git",
            "git+ssh://git@github.com/owner/repo.git",
            None,
        );
        ok(
            "git+https://example.com/g.git",
            "git+https://example.com/g.git",
            None,
        );
        ok("git+file:///srv/g", "git+file:///srv/g", None);
        for bad in [
            "https://example.com/file.md",
            "http://github.com/owner/repo",
            "https://github.com/owner",
            "https://github.com/owner/repo/blob/main/x.md",
            "https://github.com/owner/repo/tree/..",
            concat!("git+https://u:", "p@example.com/g.git"),
            "ftp://example.com/g",
            "relative/path",
            "host:path",
        ] {
            assert!(normalise_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_rejected_url_never_shows_its_user_info() {
        let secret = concat!("hunter", "2");
        for url in [
            format!("git+https://user:{secret}@example.com/g.git"),
            format!("https://user:{secret}@github.com/o/r"),
            format!("https://user:{secret}@example.com/file.md"),
            format!("user:{secret}@example.com:o/r.git"),
            format!("ftp://user:{secret}@example.com/g"),
        ] {
            let e = normalise_url(&url).expect_err(&shown_url(&url));
            assert!(!e.0.contains(secret), "{}", e.0);
            assert!(e.0.contains("***@"), "{}", e.0);
            let mut lock = Lock::default();
            let e = lock
                .set("s", Entry::git(url.clone(), SHA1))
                .expect_err("refused");
            assert!(!e.0.contains(secret), "{}", e.0);
        }
        assert_eq!(
            shown_url("git+ssh://git@example.com/o/r.git"),
            "git+ssh://***@example.com/o/r.git"
        );
        assert_eq!(
            shown_url("git+https://example.com/a@b"),
            "git+https://example.com/a@b"
        );
        assert_eq!(shown_url("git+file:///srv/g"), "git+file:///srv/g");
    }

    #[test]
    fn file_urls_name_absolute_paths() {
        assert_eq!(file_url_path("git+file:///srv/x"), Some("/srv/x"));
        assert_eq!(file_url_path("git+file:///srv/x/"), Some("/srv/x/"));
        assert_eq!(file_url_path("git+file:///"), Some("/"));
        assert_eq!(file_url_path("file:///srv/x"), None);
        assert_eq!(file_url_path("git+file:///srv//x"), None);
        assert_eq!(file_url_path("git+file:///srv/./x"), None);
    }
}
