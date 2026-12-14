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

use crate::fence::{self, FenceRecovery, FenceScanner};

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

/// The zero-based, end-exclusive range of physical lines covered by an
/// anchor. Only LF advances a physical line, even inside Markdown.
pub fn find(text: &str, anchor: &Anchor) -> Option<Range<usize>> {
    select(text, anchor).map(|(range, _)| range)
}

/// Physical line numbers and the exact source bytes named by an anchor.
/// A heading section may start or end within a physical line at a bare CR.
pub fn select<'a>(text: &'a str, anchor: &Anchor) -> Option<(Range<usize>, &'a str)> {
    let wanted = match anchor {
        Anchor::Lines(a, b) => {
            if *a == 0 || a > b {
                return None;
            }
            let mut lines = text.split_inclusive('\n');
            let start: usize = lines.by_ref().take(a - 1).map(str::len).sum();
            let mut end = start;
            for _ in *a..=*b {
                end += lines.next()?.len();
            }
            return Some((a - 1..*b, &text[start..end]));
        }
        Anchor::Heading(wanted) => wanted,
    };
    let headings = heading_spans(text);
    let mut seen = std::collections::HashMap::new();
    for (i, heading) in headings.iter().enumerate() {
        let base = slug(&heading.text);
        let n = seen.entry(base.clone()).or_insert(0usize);
        let this = if *n == 0 { base } else { format!("{base}-{n}") };
        *n += 1;
        if this == *wanted {
            let start = heading.span.start;
            let end = headings[i + 1..]
                .iter()
                .find(|next| next.level <= heading.level)
                .map_or(text.len(), |next| next.span.start);
            let section = &text[start..end];
            let first = text[..start].matches('\n').count();
            return Some((first..first + section.lines().count(), section));
        }
    }
    None
}

/// A genuine closing line for an unfinished fence, or `None` if closed or
/// indeterminate. Use [`FenceScanner::recovery`] to distinguish those cases.
pub fn unclosed_fence(text: &str) -> Option<String> {
    match FenceScanner::scan(text).recovery() {
        FenceRecovery::Unclosed(line) => Some(line),
        FenceRecovery::Closed | FenceRecovery::DepthLimitExceeded => None,
    }
}

/// Section headings outside fences, with zero-based Markdown line, level
/// and text. The original line must start with up to three spaces then the
/// ATX hashes. `- # Adopted` and `> # Quoted` are excluded. A continuation
/// such as `  # Inside` qualifies. CR, LF and CRLF each advance one line.
pub fn atx_headings(text: &str) -> Vec<(usize, usize, String)> {
    heading_spans(text)
        .into_iter()
        .map(|h| (h.line, h.level, h.text))
        .collect()
}

/// An addressable ATX heading and the byte range of its entire Markdown
/// line, including its terminator if present.
#[derive(Debug)]
pub struct Heading {
    line: usize,
    pub span: Range<usize>,
    pub level: usize,
    pub text: String,
}

/// Use exact byte positions for slicing a body, including bare-CR sections.
pub fn heading_spans(text: &str) -> Vec<Heading> {
    let mut out = Vec::new();
    let mut fences = FenceScanner::default();
    let mut offset = 0;
    for (i, raw) in fence::lines_inclusive(text).enumerate() {
        let start = offset;
        offset += raw.len();
        let line = raw.trim_end_matches(['\r', '\n']);
        if fences.skip_line(line) {
            continue;
        }
        let Some((level, after)) = fence::atx(line) else {
            continue;
        };
        // A closing run of `#` is no part of the text.
        let text = after.trim();
        let text = match text.trim_end_matches('#') {
            t if t.len() < text.len() && (t.is_empty() || t.ends_with([' ', '\t'])) => t.trim_end(),
            _ => text,
        };
        out.push(Heading {
            line: i,
            span: start..offset,
            level,
            text: text.to_string(),
        });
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

    #[test]
    fn closer_recovery() {
        for (open, literal, close) in [
            ("````md", "```", "````"),
            ("~~~a`b", "````", "~~~"),
            ("```", "~~~~", "```"),
            ("~~~", "    ~~~", "~~~"),
            ("```", "```\u{a0}", "```"),
            ("```", "```` \u{2003}\t", "```"),
            ("- item\n  ```", "      ```", "  ```"),
            ("1)\t~~~~", "\t~~~", "    ~~~~"),
        ] {
            let pad = close.trim_end_matches(['`', '~']);
            let body = format!("{open}\r\n{literal}\r\n{pad}# Hidden");
            assert!(atx_headings(&body).is_empty(), "{body:?}");
            assert_eq!(unclosed_fence(&body).as_deref(), Some(close), "{body:?}");
            let fixed = format!("{body}\n{close}\n# Visible");
            assert_eq!(unclosed_fence(&fixed), None, "{fixed:?}");
            let at = body.lines().count() + 1;
            assert_eq!(atx_headings(&fixed), [(at, 1, String::from("Visible"))]);
        }
    }

    #[test]
    fn list_sections() {
        let doc = "# Start\n- sample\n\t```\n  # Hidden\n  - code\n\n  ```\n  # Inside\n# End";
        assert_eq!(unclosed_fence(doc), None);
        let section = |s: &str| find(doc, &Anchor::Heading(s.into()));
        assert_eq!(section("hidden"), None);
        assert_eq!(section("start"), Some(0..7));
        assert_eq!(section("inside"), Some(7..8));
        assert_eq!(section("end"), Some(8..9));
    }

    #[test]
    fn physical_line_anchors() {
        let text = "step 1\rstep 2\nERROR\n";
        let anchor = Anchor::parse("L2-L2").expect("line range");
        assert_eq!(find(text, &anchor), Some(1..2));
        assert_eq!(select(text, &anchor), Some((1..2, "ERROR\n")));
        assert_eq!(find(text, &Anchor::Lines(3, 3)), None);
        let first = select(text, &Anchor::Lines(1, 1)).expect("first");
        assert_eq!(first.1, "step 1\rstep 2\n");
    }

    #[test]
    fn heading_bytes() {
        let text = "before\r# First\rbody\r# Next\r\nmore";
        let first = Anchor::Heading("first".into());
        let next = Anchor::Heading("next".into());
        assert_eq!(select(text, &first), Some((0..1, "# First\rbody\r")));
        assert_eq!(select(text, &next), Some((0..2, "# Next\r\nmore")));
        let headings = heading_spans(text);
        assert_eq!(&text[headings[1].span.clone()], "# Next\r\n");
    }

    #[test]
    fn section_positions() {
        let text = "- # Adopted\r  ## Inside\r\n> # Quoted\n# Final\r    # Indented";
        let expected = [(1, 2, "Inside".to_owned()), (3, 1, "Final".to_owned())];
        assert_eq!(atx_headings(text), expected);
        let at = |s: &str| find(text, &Anchor::Heading(s.into()));
        assert_eq!(at("adopted"), None);
        assert_eq!(at("quoted"), None);
        assert_eq!(at("inside"), Some(0..2));
        assert_eq!(at("final"), Some(2..3));
        assert_eq!(find(text, &Anchor::Lines(5, 5)), None);
    }

    #[test]
    fn recovery_endings() {
        for eol in ["\n", "\r\n", "\r"] {
            let blank = eol.repeat(2);
            for tail in ["", eol, blank.as_str()] {
                let body = format!("- outer{eol}  1) ````例{eol}     text{tail}");
                let close = unclosed_fence(&body).expect("nested fence");
                assert_eq!(close, "     ````");
                let sep = if tail.is_empty() { eol } else { "" };
                let fixed = format!("{body}{sep}{close}{eol}# Decision");
                let at = if tail == blank { 5 } else { 4 };
                assert_eq!(unclosed_fence(&fixed), None, "{fixed:?}");
                assert_eq!(atx_headings(&fixed), [(at, 1, String::from("Decision"))]);
            }
        }
    }
}
