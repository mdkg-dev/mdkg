//! The time a commit or a ref's log entry is dated with now, as `git var
//! GIT_COMMITTER_IDENT` prints it after the identity (`<epoch> <+zzzz>`),
//! computed in-process: the seconds since the epoch and this process's
//! local time zone (`TZ`, as git takes it).

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// Host inputs for native Git commits. Configuration files are listed in
/// increasing precedence before the repository and worktree configuration.
#[derive(Clone, Debug, Default)]
pub struct CommitConfig {
    pub files: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    /// The caller's `GIT_COMMITTER_NAME`, when set (even empty): the
    /// committer's name ahead of any configuration, as for git.
    pub committer_name: Option<OsString>,
    /// The caller's `GIT_COMMITTER_EMAIL`, when set (even empty): the
    /// committer's email ahead of any configuration, as for git.
    pub committer_email: Option<OsString>,
    /// Inline Git configuration can affect branch tracking.
    pub has_inline_config: bool,
}

/// Where git reads a config file its environment names by a relative
/// path, for a caller in `cwd`: git moves to the top of the worktree it
/// runs in before it reads config, and stays put outside one. Fails when
/// the caller's folder is unknown, or lies in a checkout that can't be
/// resolved in process: what can't be resolved isn't guessed.
pub fn caller_config_path(cwd: Option<&Path>, path: &Path) -> io::Result<PathBuf> {
    if !path.is_relative() {
        return Ok(path.to_owned());
    }
    let cwd =
        cwd.ok_or_else(|| crate::failure("relative Git configuration needs the caller directory"))?;
    let root = match crate::discover::locate(cwd) {
        Some(layout) => layout.map_err(crate::failure)?.2,
        None if cwd.ancestors().any(|p| p.join(".git").exists()) => {
            return Err(crate::failure(
                "cannot resolve relative Git configuration in process",
            ));
        }
        None => cwd.to_path_buf(),
    };
    Ok(root.join(path))
}

/// Characters Git's `crud()` in `ident.c` strips from both ends of an
/// identity field (and refuses when a field consists solely of them):
/// ASCII control/space bytes and `, : ; < > " \ '`. Leading and trailing
/// `.` are not crud in Git and are preserved (e.g. `Pat Example Jr.`).
pub(super) fn is_crud(c: char) -> bool {
    c <= ' ' || matches!(c, ',' | ':' | ';' | '<' | '>' | '"' | '\\' | '\'')
}

/// Normalize an identity field as Git's `strbuf_addstr_without_crud` does:
/// trim leading and trailing [`is_crud`] characters, then strip any
/// interior `<`, `>`, or `\n`. Leading and trailing `.` are left intact,
/// matching Git.
fn without_crud(raw: &str) -> String {
    raw.trim_matches(is_crud)
        .chars()
        .filter(|&c| !matches!(c, '\n' | '<' | '>'))
        .collect()
}

/// Resolve the graph committer as `git -c user.useConfigOnly=true var
/// GIT_COMMITTER_IDENT` does, without executing Git. Each of the name and
/// email on its own: the caller's `GIT_COMMITTER_NAME` or
/// `GIT_COMMITTER_EMAIL` ([`CommitConfig`]), else `committer.*`, else
/// `user.*`, from the config files (global, as the caller names them) and
/// then the repository's, the later winning. The one identity authors and
/// commits a graph commit: `GIT_AUTHOR_*` names git's author, not its
/// committer, so it selects nothing here, and `EMAIL` is one of git's
/// guesses, which `useConfigOnly` turns off. Inline Git config overrides
/// don't select it either.
pub fn configured(repo: &Path, settings: &CommitConfig) -> io::Result<super::Ident> {
    use gix::config::{
        File, Source,
        file::{Metadata, includes, init},
    };

    let (git_dir, common, _, _) = crate::discover::at_top(repo)
        .ok_or_else(|| crate::failure("cannot resolve this checkout in process"))?
        .map_err(crate::failure)?;
    let mut paths = Vec::new();
    for path in &settings.files {
        let path = caller_config_path(settings.cwd.as_deref(), path)?;
        paths.push(Metadata::from(Source::User).at(path));
    }
    paths.push(Metadata::from(Source::Local).at(common.join("config")));
    let branch = crate::head_ref(&git_dir)?
        .map(gix::refs::FullName::try_from)
        .transpose()
        .map_err(|_| crate::failure("invalid HEAD branch"))?;
    let options = init::Options {
        includes: includes::Options::follow(
            gix::config::path::interpolate::Context {
                home_dir: settings.home.as_deref(),
                ..Default::default()
            },
            includes::conditional::Context {
                git_dir: Some(&git_dir),
                branch_name: branch.as_ref().map(AsRef::as_ref),
            },
        )
        .strict(),
        ..Default::default()
    };
    let read = |paths: &mut dyn Iterator<Item = Metadata>| {
        File::from_paths_metadata_buf(paths, &mut Vec::new(), false, options)
            .map_err(|_| crate::failure("could not read Git commit identity configuration"))
    };
    let mut config =
        read(&mut paths.into_iter())?.ok_or_else(|| crate::failure("missing Git configuration"))?;
    if config
        .boolean("extensions.worktreeConfig")
        .map_err(|_| crate::failure("invalid extensions.worktreeConfig"))?
        .unwrap_or(false)
        && let Some(worktree) = read(&mut std::iter::once(
            Metadata::from(Source::Worktree).at(git_dir.join("config.worktree")),
        ))?
    {
        config
            .append(worktree)
            .map_err(|_| crate::failure("invalid worktree configuration"))?;
    }
    // A set environment variable overrides config even when empty or all
    // crud: after Git's crud trimming, an empty name or email is refused
    // below by `stored_as_is` instead of falling back to config.
    let field =
        |env: Option<&OsStr>, var: &str, which: &str, fallback: &str| -> io::Result<String> {
            let raw = match env {
                Some(value) => value
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| crate::failure(format!("invalid {var}")))?,
                None => config
                    .string(which)
                    .or_else(|| config.string(fallback))
                    .and_then(|v| String::from_utf8(v.into()).ok())
                    .ok_or_else(|| crate::failure(format!("missing or invalid Git {fallback}")))?,
            };
            Ok(without_crud(&raw))
        };
    let stamp = Stamp::now()
        .ok_or_else(|| crate::failure("cannot resolve the configured time zone in process"))?;
    let ident = super::Ident {
        name: field(
            settings.committer_name.as_deref(),
            "GIT_COMMITTER_NAME",
            "committer.name",
            "user.name",
        )?,
        email: field(
            settings.committer_email.as_deref(),
            "GIT_COMMITTER_EMAIL",
            "committer.email",
            "user.email",
        )?,
        offset_minutes: stamp.offset_minutes,
        reflog_seconds: None,
    };
    if !ident.stored_as_is() {
        return Err(crate::failure(
            "configured identity is not a valid Git signature",
        ));
    }
    Ok(ident)
}

/// A moment as git writes it in an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Seconds since the Unix epoch.
    pub seconds: i64,
    /// The local time zone's offset from UTC, in minutes east.
    pub offset_minutes: i32,
}

impl Stamp {
    /// Now, in the local time zone, when it is one git and this process
    /// agree on ([`zone_agrees_with_git`]); `None` otherwise, when git's own
    /// answer is the one to use.
    pub fn now() -> Option<Self> {
        zone_agrees_with_git().then(|| {
            let now = gix::date::Time::now_local_or_utc();
            Stamp {
                seconds: now.seconds,
                offset_minutes: now.offset / 60,
            }
        })
    }

    /// `<epoch> <+zzzz>`, as git prints it.
    pub fn render(&self) -> String {
        let sign = if self.offset_minutes < 0 { '-' } else { '+' };
        let minutes = self.offset_minutes.abs();
        format!(
            "{} {sign}{:02}{:02}",
            self.seconds,
            minutes / 60,
            minutes % 60
        )
    }
}

/// Date both sides of a direct ref update as the same committer. Explicit
/// dates outside the formats we can read unambiguously are Git's to handle.
pub(super) fn reflog_time(offset_minutes: i32) -> Option<gix::date::Time> {
    let Some(date) = std::env::var_os("GIT_COMMITTER_DATE").filter(|date| !date.is_empty()) else {
        return Some(gix::date::Time::new(
            super::now_seconds(),
            offset_minutes * 60,
        ));
    };
    let date = date.to_str()?.trim();
    let raw = date.strip_prefix('@').unwrap_or(date);
    let mut fields = raw.split_ascii_whitespace();
    let first = fields.next()?;
    if first.bytes().all(|b| b.is_ascii_digit()) {
        let seconds: i64 = first.parse().ok()?;
        let zone = fields.next();
        if fields.next().is_some() || (seconds < 100_000_000 && (raw == date || zone.is_none())) {
            return None;
        }
        let Some(zone) = zone else {
            // The identity has Git's resolved local offset for this date.
            return Some(gix::date::Time::new(seconds, offset_minutes * 60));
        };
        let (sign, digits) = zone.split_at_checked(1)?;
        if !matches!(sign, "+" | "-")
            || digits.len() != 4
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let hours: i32 = digits[..2].parse().ok()?;
        let minutes: i32 = digits[2..].parse().ok()?;
        if hours >= 24 || minutes >= 60 {
            return None;
        }
        let offset = (hours * 60 + minutes) * 60;
        return Some(gix::date::Time::new(
            seconds,
            if sign == "-" { -offset } else { offset },
        ));
    }
    // A calendar date needs a time and an explicit zone. Git resolves
    // other forms itself, including calendar dates in the caller's zone.
    let (clock, zone) = date.rsplit_once(['+', '-'])?;
    if !clock.contains(':')
        || !matches!(
            zone.as_bytes(),
            [h1, h2, m1, m2] | [h1, h2, b':', m1, m2]
                if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit)
        )
    {
        return None;
    }
    let time = gix::date::parse(date, None).ok()?;
    (time.seconds >= 0 && time.offset % 60 == 0).then_some(time)
}

/// Where the zone files both git (the C library) and this process read
/// a `TZ` name from, when no `TZDIR` names another.
const ZONEINFO: &str = "/usr/share/zoneinfo";

/// Whether this process dates a moment in the time zone git does: when
/// `TZ` is unset (both read the system's local zone), or names a zone file
/// in the time zone database (`Asia/Kolkata`, `:Europe/London`, `UTC`).
/// Any other `TZ` is left to git: a POSIX rule (`CET-1CEST`, or one with
/// hours outside 0 to 24), which the C library and jiff read differently,
/// a path, an empty or unknown name, or one under a `TZDIR`.
fn zone_agrees_with_git() -> bool {
    let Some(tz) = std::env::var_os("TZ") else {
        return true;
    };
    if std::env::var_os("TZDIR").is_some() {
        return false;
    }
    let tz = tz.to_string_lossy();
    let name = tz.strip_prefix(':').unwrap_or(&tz);
    let named = !name.is_empty()
        && name.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-+".contains(&b))
        });
    let mut magic = [0u8; 4];
    named
        && std::fs::File::open(std::path::Path::new(ZONEINFO).join(name))
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
            .is_ok_and(|()| &magic == b"TZif")
}

#[cfg(test)]
mod tests;
