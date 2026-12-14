//! Excerpts: the text a node's source keys point at, as a pack holds it.
//! Format document §8.4, "Packs".
//!
//! - A one-file target's text is the whole file, or the lines or heading
//!   section its anchor names ([`mdkg_format::source_anchor`]), byte for
//!   byte.
//! - The text is cut at a cap of tokens per pointer, `sources.excerpt_budget`
//!   ([`budget_from_config`], default [`DEFAULT_TOKENS`]), on a line
//!   boundary.
//! - A target that can't be read, a folder, or bytes that aren't UTF-8 give
//!   no text, only a [`State`] and why.
//!
//! The text is data: it's never parsed for links, refs, includes or
//! frontmatter, and a node that carries authority (a `rule`, an accepted
//! `dec`) gets none ([`mdkg_format::source::refusal`]). Reading never
//! touches the network and starts no process.

use mdkg_format::Code;
use mdkg_format::hash::Digest;
use mdkg_format::source::Source;
use mdkg_format::source_anchor::{self, Anchor};
use serde_json::Value;

use crate::source::{Resolution, Sources};

/// The most tokens one pointer's text takes in a pack, by default.
pub const DEFAULT_TOKENS: usize = 2000;
/// Bytes a token is estimated at, as a pack estimates them.
const BYTES_PER_TOKEN: usize = 4;

/// `sources.excerpt_budget`, a positive integer, else [`DEFAULT_TOKENS`].
pub fn budget_from_config(config: &Value) -> usize {
    config
        .pointer("/sources/excerpt_budget")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_TOKENS)
}

/// What reading a node's source gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The text, and the target's digest is the node's.
    Ok,
    /// The text, but the target changed since the node recorded its digest.
    Drift,
    /// The text, but the node's digest is missing or malformed, so drift
    /// can't be told.
    BadDigest,
    /// The target can't be read here: its repository or commit isn't on
    /// this machine, and the cache doesn't hold it.
    NotCached,
    /// No source name, or one that's neither `.` nor a lock row.
    Unknown,
    /// No path, or one that names nothing in the source.
    MissingPath,
    /// An anchor that isn't a line range or names nothing, or one on a
    /// folder.
    MissingAnchor,
    /// The node may not carry a source: a `rule`, an accepted `dec`, or a
    /// type that isn't knowledge.
    Refused,
    /// The target is a folder: it has no one text.
    Folder,
    /// The target's bytes aren't UTF-8 text.
    NotText,
    /// The target is over `sources.limits`: refused whole.
    TooLarge,
    /// The source couldn't be read (no checkout here, an error reading).
    Unreadable,
}

impl State {
    /// The name output uses.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Drift => "drift",
            State::BadDigest => "bad_digest",
            State::NotCached => "not_cached",
            State::Unknown => "unknown",
            State::MissingPath => "missing_path",
            State::MissingAnchor => "missing_anchor",
            State::Refused => "refused",
            State::Folder => "folder",
            State::NotText => "not_text",
            State::TooLarge => "too_large",
            State::Unreadable => "unreadable",
        }
    }

    /// Whether an excerpt in this state has text.
    pub fn has_text(self) -> bool {
        matches!(self, State::Ok | State::Drift | State::BadDigest)
    }
}

/// A node's source text, as far as it could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// The node's source keys, as stored.
    pub source: Source,
    pub state: State,
    /// Why there's no text, or what's wrong with the digest; `None` when
    /// the state says it all.
    pub detail: Option<String>,
    /// The target's digest, when it was read.
    pub digest: Option<String>,
    /// The file's lines the text holds, 1-based and inclusive; `None` with
    /// no text, or an empty one.
    pub lines: Option<(usize, usize)>,
    /// The lines the anchor names (the whole file with none), before the
    /// cap; `None` with no text.
    pub named: Option<(usize, usize)>,
    /// Lines in the file; `None` with no text.
    pub total_lines: Option<usize>,
    /// The text was cut at the token cap.
    pub cut: bool,
    /// The cap it was cut at, in tokens.
    pub cap: usize,
    /// The text, byte for byte from the target; `None` unless
    /// [`State::has_text`].
    pub text: Option<String>,
}

impl Excerpt {
    fn without_text(source: &Source, cap: usize, state: State, detail: Option<String>) -> Self {
        Self {
            source: source.clone(),
            state,
            detail,
            digest: None,
            lines: None,
            named: None,
            total_lines: None,
            cut: false,
            cap,
            text: None,
        }
    }
}

/// The excerpt of a node of `node_type` with `status` and the source keys
/// `source`, read through `sources` (`Err` with why when they can't be
/// opened here), cut to `cap` tokens.
pub fn excerpt(
    sources: Result<&Sources, &str>,
    node_type: &str,
    status: Option<&str>,
    source: &Source,
    cap: usize,
) -> Excerpt {
    let none = |state, detail: Option<String>| Excerpt::without_text(source, cap, state, detail);
    if let Some((_, why)) = mdkg_format::source::refusal(node_type, status) {
        return none(State::Refused, Some(why));
    }
    let Some(name) = source.name.as_deref() else {
        return none(State::Unknown, Some("no source name".into()));
    };
    let Some(path) = source.path.as_deref() else {
        return none(State::MissingPath, Some("no source path".into()));
    };
    let sources = match sources {
        Ok(sources) => sources,
        Err(why) => return none(State::Unreadable, Some(why.to_string())),
    };
    // A cache that can't keep what was read (a read-only checkout) still
    // gives the bytes, as validate reads them.
    let target = match sources.read_target(name, path) {
        Ok((found, _)) => found,
        Err(e) => {
            let state = match e.diagnostic.code {
                Code::SourceTooLarge => State::TooLarge,
                _ => State::Unreadable,
            };
            return none(state, Some(e.diagnostic.message.clone()));
        }
    };
    let target = match target {
        Resolution::Found(target) => target,
        Resolution::Unknown => {
            return none(
                State::Unknown,
                Some(format!("source {name:?} isn't in the lock")),
            );
        }
        Resolution::NotCached | Resolution::NoCommit => return none(State::NotCached, None),
        Resolution::NoPath => {
            return none(
                State::MissingPath,
                Some(format!("source {name:?} has nothing at {path:?}")),
            );
        }
    };
    let digest = target.digest.to_string();
    let one_file = target.files.len() == 1 && target.files[0].path.is_empty();
    if !one_file {
        let mut e = none(
            State::Folder,
            Some(format!("a folder of {} files", target.files.len())),
        );
        if source.anchor.is_some() {
            e.state = State::MissingAnchor;
            e.detail = Some("an anchor names a place in one file, not a folder".into());
        }
        e.digest = Some(digest);
        return e;
    }
    let Ok(text) = std::str::from_utf8(&target.files[0].bytes) else {
        let mut e = none(State::NotText, Some("the file isn't UTF-8 text".into()));
        e.digest = Some(digest);
        return e;
    };
    let total_lines = text.lines().count();
    let (range, selected) = match source.anchor.as_deref() {
        None => (0..total_lines, text),
        Some(anchor) => match Anchor::parse(anchor).and_then(|a| source_anchor::select(text, &a)) {
            Some(selection) => selection,
            None => {
                let mut e = none(
                    State::MissingAnchor,
                    Some(format!("{path:?} has no {anchor:?}")),
                );
                e.digest = Some(digest);
                return e;
            }
        },
    };
    let to_lines = |n: usize| (n > 0).then(|| (range.start + 1, range.start + n));
    let (state, detail) = match source.digest.as_deref().map(|d| (d, Digest::parse(d))) {
        None => (State::BadDigest, Some("the node records no digest".into())),
        Some((text, None)) => (
            State::BadDigest,
            Some(format!("the node's digest {text:?} isn't sha256:<hex>")),
        ),
        Some((_, Some(recorded))) if recorded != target.digest => (
            State::Drift,
            Some(format!(
                "the text changed since the node recorded {recorded}"
            )),
        ),
        Some(_) => (State::Ok, None),
    };
    Excerpt {
        source: source.clone(),
        state,
        detail,
        digest: Some(digest),
        lines: to_lines(range.len()),
        named: to_lines(range.len()),
        total_lines: Some(total_lines),
        cut: false,
        cap: usize::MAX,
        text: Some(selected.to_string()),
    }
    .cut_to(cap)
}

impl Excerpt {
    /// This excerpt cut to `cap` tokens on a line boundary, as [`excerpt`]
    /// cuts it: one read serves an uncut use (the index's) and a capped
    /// one (a pack's).
    pub fn cut_to(&self, cap: usize) -> Excerpt {
        let mut e = self.clone();
        e.cap = cap;
        if let Some(text) = &self.text {
            let lines: Vec<&str> = text.split_inclusive('\n').collect();
            let (shown, kept, cut) = capped(&lines, cap.saturating_mul(BYTES_PER_TOKEN));
            let start = self.named.map_or(1, |(a, _)| a);
            e.lines = (kept > 0).then(|| (start, start + kept - 1));
            e.cut = self.cut || cut;
            e.text = Some(shown);
        }
        e
    }
}

/// The whole lines of `lines` that fit in `max_bytes`: the text, how many
/// lines it holds, and whether any were left out. A first line longer than
/// the cap is cut on a char boundary and counts as held.
fn capped(lines: &[&str], max_bytes: usize) -> (String, usize, bool) {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if out.len() + line.len() > max_bytes {
            if i == 0 {
                let mut end = max_bytes.min(line.len());
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&line[..end]);
                return (out, usize::from(end > 0), true);
            }
            return (out, i, true);
        }
        out.push_str(line);
    }
    (out, lines.len(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_cap_reads_from_the_config_with_a_default() {
        assert_eq!(budget_from_config(&json!({})), DEFAULT_TOKENS);
        assert_eq!(
            budget_from_config(&json!({"sources": {"excerpt_budget": 50}})),
            50
        );
        assert_eq!(
            budget_from_config(&json!({"sources": {"excerpt_budget": 0}})),
            DEFAULT_TOKENS,
            "0 isn't a cap"
        );
    }

    #[test]
    fn capping_keeps_whole_lines_and_chars() {
        let lines = ["one\n", "two\n", "three\n"];
        assert_eq!(capped(&lines, 100), ("one\ntwo\nthree\n".into(), 3, false));
        assert_eq!(capped(&lines, 9), ("one\ntwo\n".into(), 2, true));
        assert_eq!(capped(&lines, 7), ("one\n".into(), 1, true));
        assert_eq!(capped(&["ééé\n"], 3), ("é".into(), 1, true));
        assert_eq!(capped(&["ééé\n"], 1), (String::new(), 0, true));
        assert_eq!(capped(&[], 10), (String::new(), 0, false));

        let mut e = Excerpt::without_text(&Source::default(), 5, State::Ok, None);
        e.text = Some("step 1\rstep 2\nERROR\n".into());
        e.named = Some((1, 2));
        let cut = e.cut_to(4);
        assert_eq!(cut.text.as_deref(), Some("step 1\rstep 2\n"));
        assert_eq!(cut.lines, Some((1, 1)));
    }
}
