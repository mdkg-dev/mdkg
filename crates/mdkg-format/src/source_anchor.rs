//! Anchors: a place in one source file, named by `x-mdkg.source.anchor`.
//! Format document §8.3, "Anchors and checks".
//!
//! - `L<n>` is line n, and `L<a>-L<b>` lines a to b, 1-based and
//!   inclusive.
//! - Anything else is a heading slug ([`slug`], version [`SLUG_VERSION`]):
//!   the section from that Markdown heading to the next heading of the same
//!   or a higher level, or the end of the file.
//!
//! The text is data: only its lines and its `#` headings are looked at, and
//! headings inside fenced code blocks don't count.

use std::ops::Range;

/// The version of the slug rules. A change to [`slug`] is a new version.
pub const SLUG_VERSION: u32 = 1;

/// A parsed anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// Lines, 1-based and inclusive.
    Lines(usize, usize),
    /// A heading slug.
    Heading(String),
}

impl Anchor {
    /// Reads an anchor. `None` for an empty one, or a line range that
    /// starts at 0 or ends before it starts.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let line = |s: &str| -> Option<usize> {
            let digits = s.strip_prefix('L')?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            digits.parse().ok().filter(|n| *n > 0)
        };
        let looks_like_lines =
            text.starts_with('L') && text[1..].starts_with(|c: char| c.is_ascii_digit());
        if looks_like_lines {
            let (a, b) = match text.split_once('-') {
                Some((a, b)) => (line(a)?, line(b)?),
                None => {
                    let n = line(text)?;
                    (n, n)
                }
            };
            return (a <= b).then_some(Self::Lines(a, b));
        }
        Some(Self::Heading(text.to_string()))
    }
}

/// A heading's slug, version 1: the heading text lowercased; letters,
/// digits, `-` and `_` kept; each whitespace character becomes `-`; every
/// other character is dropped. Repeats in one file take `-1`, `-2` and so
/// on, in order ([`find`]).
pub fn slug(heading: &str) -> String {
    let mut out = String::with_capacity(heading.len());
    for c in heading.trim().chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else if c.is_whitespace() {
            out.push('-');
        }
    }
    out
}

/// The lines (0-based, end exclusive) `anchor` names in `text`, or `None`
/// when it names none: a line range past the end, or no heading with that
/// slug.
pub fn find(text: &str, anchor: &Anchor) -> Option<Range<usize>> {
    let lines: Vec<&str> = text.lines().collect();
    match anchor {
        Anchor::Lines(a, b) => (*b <= lines.len()).then(|| a - 1..*b),
        Anchor::Heading(wanted) => {
            let headings = headings(&lines);
            let mut seen: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (i, &(at, level, ref text)) in headings.iter().enumerate() {
                let base = slug(text);
                let n = seen.entry(base.clone()).or_insert(0);
                let this = if *n == 0 { base } else { format!("{base}-{n}") };
                *n += 1;
                if this == *wanted {
                    let end = headings[i + 1..]
                        .iter()
                        .find(|(_, l, _)| *l <= level)
                        .map_or(lines.len(), |(line, _, _)| *line);
                    return Some(at..end);
                }
            }
            None
        }
    }
}

/// An open fenced code block: its marker and run length.
type Fence = Option<(char, usize)>;

/// Steps the fenced-code-block state past `line`. Returns the line's text
/// past its indent when it's outside any block and isn't a fence line, or
/// `None` when it's code or a fence.
fn step<'a>(fence: &mut Fence, line: &'a str) -> Option<&'a str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return fence.is_none().then_some(line);
    }
    let rest = &line[indent..];
    if let Some(m @ ('`' | '~')) = rest.chars().next() {
        let run = rest.chars().take_while(|c| *c == m).count();
        // A backtick fence's info string holds no backtick: ```a`b is
        // text, not a fence (CommonMark 0.31, 4.5).
        let opens = !(m == '`' && rest[run..].contains('`'));
        if run >= 3 && (fence.is_some() || opens) {
            match *fence {
                None => *fence = Some((m, run)),
                // A closing fence is the marker run alone: text after
                // it (```still-code) leaves the block open.
                Some((open, len)) if open == m && run >= len && rest[run..].trim().is_empty() => {
                    *fence = None
                }
                Some(_) => {}
            }
            return None;
        }
    }
    fence.is_none().then_some(rest)
}

/// The line that closes the fenced code block `text` leaves open, if it
/// leaves one open: so what follows `text` isn't read as code.
pub fn unclosed_fence(text: &str) -> Option<String> {
    let mut fence = None;
    for line in text.lines() {
        step(&mut fence, line);
    }
    fence.map(|(m, run)| m.to_string().repeat(run))
}

/// Every ATX heading of `text` outside fenced code blocks (CommonMark
/// 0.31, 4.2 and 4.5): its 0-based line, level and text. The one scanner
/// for whatever reads or edits a body's sections.
pub fn atx_headings(text: &str) -> Vec<(usize, usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    headings(&lines)
}

/// Every ATX heading outside fenced code blocks: its line, level and
/// text.
fn headings(lines: &[&str]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut fence: Fence = None;
    for (i, line) in lines.iter().enumerate() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let Some(rest) = step(&mut fence, line) else {
            continue;
        };
        if indent > 3 {
            continue;
        }
        let level = rest.chars().take_while(|c| *c == '#').count();
        if level == 0 || level > 6 {
            continue;
        }
        let after = &rest[level..];
        if !(after.is_empty() || after.starts_with([' ', '\t'])) {
            continue;
        }
        // A closing run of `#` is no part of the text.
        let text = after.trim();
        let text = match text.trim_end_matches('#') {
            t if t.len() < text.len() && (t.is_empty() || t.ends_with([' ', '\t'])) => t.trim_end(),
            _ => text,
        };
        out.push((i, level, text.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "\
# Guide
intro
## Steering in practice
one
```
# not a heading
```
### Deeper
two
## Steering in practice
again
# Next ##
end
";

    #[test]
    fn line_ranges() {
        assert_eq!(Anchor::parse("L3"), Some(Anchor::Lines(3, 3)));
        assert_eq!(Anchor::parse("L2-L4"), Some(Anchor::Lines(2, 4)));
        assert_eq!(Anchor::parse("L0"), None);
        assert_eq!(Anchor::parse("L4-L2"), None);
        assert_eq!(Anchor::parse("L2-4"), None);
        assert_eq!(Anchor::parse(""), None);
        assert_eq!(find(DOC, &Anchor::Lines(2, 3)), Some(1..3));
        assert_eq!(find(DOC, &Anchor::Lines(13, 13)), Some(12..13));
        assert_eq!(find(DOC, &Anchor::Lines(13, 14)), None);
        // A word that starts with L is a slug.
        assert_eq!(
            Anchor::parse("Limits"),
            Some(Anchor::Heading("Limits".into()))
        );
    }

    #[test]
    fn slugs_follow_version_1() {
        assert_eq!(slug("Steering in practice"), "steering-in-practice");
        assert_eq!(slug("  R2: pinning & the lock!  "), "r2-pinning--the-lock");
        assert_eq!(slug("Naïve_Café v2.0"), "naïve_café-v20");
        assert_eq!(SLUG_VERSION, 1);
    }

    #[test]
    fn heading_sections_end_at_the_next_heading_of_their_level() {
        let at = |s: &str| find(DOC, &Anchor::Heading(s.into()));
        assert_eq!(at("guide"), Some(0..11));
        // Through the fence and the deeper heading, to the repeat.
        assert_eq!(at("steering-in-practice"), Some(2..9));
        assert_eq!(at("deeper"), Some(7..9));
        assert_eq!(at("steering-in-practice-1"), Some(9..11));
        assert_eq!(at("next"), Some(11..13));
        assert_eq!(at("not-a-heading"), None);
        assert_eq!(at("missing"), None);
    }

    #[test]
    fn an_open_fence_is_named_by_its_closing_line() {
        assert_eq!(
            unclosed_fence("text\n````md\n```\nstill code\n"),
            Some("````".into())
        );
        assert_eq!(unclosed_fence("~~~\ncode\n~~~\n"), None);
        assert_eq!(unclosed_fence("```\n```x\n"), Some("```".into()));
        assert_eq!(unclosed_fence("plain\n    ```\n"), None);
        // A backtick in a backtick fence's info string makes it text, so
        // it opens nothing; a tilde fence may have one.
        assert_eq!(unclosed_fence("body\n```bad`info\n"), None);
        assert_eq!(unclosed_fence("~~~bad`info\n"), Some("~~~".into()));
        // Inside an open block it's just code, and doesn't close it.
        assert_eq!(unclosed_fence("```\n```bad`info\n"), Some("```".into()));
    }

    #[test]
    fn a_backtick_in_the_info_string_is_no_fence_for_headings() {
        let doc = "# Top\n```a`b\n# Seen\n";
        assert_eq!(find(doc, &Anchor::Heading("seen".into())), Some(2..3));
    }

    #[test]
    fn a_fence_with_text_after_it_does_not_close_the_block() {
        let doc = "# Top\n```\n```still-code\n# Hidden\n```\n# After\n";
        let at = |s: &str| find(doc, &Anchor::Heading(s.into()));
        assert_eq!(at("hidden"), None);
        assert_eq!(at("top"), Some(0..5));
        assert_eq!(at("after"), Some(5..6));
    }
}
