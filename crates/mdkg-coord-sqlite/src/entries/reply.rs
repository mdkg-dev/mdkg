//! The findings a reviewer's reply lists, as the importer reads them
//! (FINDINGSIMPORT R1): one per `F<n>` line, with the lines after it up
//! to the next one as its text. Ported from the host's single-use verdict
//! reader (SUROUNDCLOSE), whose recording path moved here.

use super::TITLE_MAX;

/// One finding a reply lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyFinding {
    /// Its `F<n>` in the reply, which needn't be its ledger id.
    pub label: String,
    pub title: String,
    /// Its line and the lines after it, whole: a text over the ledger's
    /// bound is refused, never cut.
    pub text: String,
    pub severity: String,
}

/// A line with its list, quote, heading and emphasis marks taken off the
/// front.
fn unmarked(line: &str) -> &str {
    line.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '-' | '*' | '+' | '#' | '>' | '_' | '`' | '|')
    })
}

/// The `F<n>` `line` opens with, then anything but a letter or digit.
/// A table row (a line starting with `|`) opens none, nor does an
/// `F<n>` whose next word is a disposition (`F1 fixed: real`), as a
/// review 2 audit lists them: [`audit`] tells those.
fn label(line: &str) -> Option<&str> {
    if audit(line) {
        return None;
    }
    let line = unmarked(line);
    let rest = line.strip_prefix('F')?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let open = digits > 0
        && rest[digits..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
    open.then(|| &line[..=digits])
}

/// Whether `line` is an audit line, which opens no finding and ends the
/// one before it: a table row, or an `F<n>` whose next word is a
/// disposition.
fn audit(line: &str) -> bool {
    if line.trim_start().starts_with('|') {
        return true;
    }
    let Some(rest) = unmarked(line).strip_prefix('F') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let next: String = rest[digits..]
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    DISPOSITIONS.contains(&next.as_str())
}

/// The words an audit line names a finding's disposition with.
const DISPOSITIONS: &[&str] = &[
    "fixed",
    "deferred",
    "rejected",
    "moot",
    "verified",
    "contested",
];

/// Whether `word` is one of the severities a finding names.
fn severity_word(word: &str) -> Option<String> {
    let word = word.trim().to_ascii_lowercase();
    matches!(word.as_str(), "blocker" | "major" | "minor" | "info").then_some(word)
}

/// The severity a finding's heading names: right after its `F<n>` and
/// any separators (`F1 — major.`, `F1 (major):`, `**F1: blocker**`), a
/// severity word ending the heading, followed by punctuation or nothing,
/// never by more words (`F1: minor version upgrade` isn't one).
fn heading_severity(line: &str, label: &str) -> Option<String> {
    let rest = unmarked(line).get(label.len()..)?;
    let rest = rest.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '—' | '–' | '-' | ':' | '*' | '_' | '(' | '[' | '.')
    });
    let end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let word = severity_word(&rest[..end])?;
    let after = rest[end..].trim_start();
    after
        .chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric())
        .then_some(word)
}

/// The first explicit marker in `line`: a severity word alone inside
/// matching delimiters, `(major)` or `[major]`, or `severity: major`.
/// Mismatched delimiters (`[major)`) are no marker.
fn marked_severity(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let bracketed = lower.char_indices().find_map(|(i, open)| {
        let close = match open {
            '(' => ')',
            '[' => ']',
            _ => return None,
        };
        let inside = &lower[i + 1..];
        let end = inside.find(['(', ')', '[', ']'])?;
        (inside[end..].starts_with(close))
            .then(|| severity_word(&inside[..end]))
            .flatten()
    });
    bracketed.or_else(|| {
        let (_, rest) = lower.split_once("severity:")?;
        severity_word(
            rest.trim_start()
                .split(|c: char| !c.is_ascii_alphabetic())
                .next()?,
        )
    })
}

/// The severity finding `label`'s first `line` names: its heading's
/// first (SUROUNDCLOSE review 1 F6; FINDINGSIMPORT review 1 F3), else an
/// explicit marker in the line (in `F1: minor version upgrade loses
/// state (major)` the marker wins). `None` otherwise, and the finding
/// takes the stated verdict: a severity word in its prose (`credential
/// info leaks`) is no severity (FINDINGSIMPORT review 2 F5).
fn named_severity(line: &str, label: &str) -> Option<String> {
    heading_severity(line, label).or_else(|| marked_severity(line))
}

/// A title from `line`: one line, no control characters, its marks off,
/// cut at a character boundary to the ledger's bound (the whole line is
/// the text's first).
fn title_of(line: &str) -> String {
    let plain: String = unmarked(line)
        .replace("**", "")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let plain = plain.trim_end_matches(['*', '_', '`', ' ']);
    let mut end = plain.len().min(TITLE_MAX);
    while !plain.is_char_boundary(end) {
        end -= 1;
    }
    plain[..end].trim_end().to_owned()
}

/// The findings `reply` lists, in order. `stated` is its verdict word
/// (`minor`, `major` or `blocker`), the severity of a finding that names
/// none.
pub(crate) fn findings(reply: &str, stated: &str) -> Vec<ReplyFinding> {
    let mut blocks: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut open = false;
    for line in reply.lines() {
        if let Some(l) = label(line) {
            blocks.push((l, vec![line]));
            open = true;
        } else if audit(line) {
            open = false;
        } else if open && let Some((_, block)) = blocks.last_mut() {
            block.push(line);
        }
    }
    blocks
        .into_iter()
        .map(|(label, block)| ReplyFinding {
            label: label.to_owned(),
            title: title_of(block[0]),
            severity: named_severity(block[0], label).unwrap_or_else(|| stated.to_owned()),
            text: block.join("\n").trim_end().to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_f_line_opens_a_finding_with_the_lines_after_it() {
        let reply = "Verdict: major\n\nSummary.\n\n**F1 — major.** Retry never stops.\nIt loops.\n\n- F2: a nit (minor)\nF10. Third\nF2x is no finding\n";
        let found = findings(reply, "major");
        let labels: Vec<&str> = found.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["F1", "F2", "F10"]);
        assert_eq!(found[0].title, "F1 — major. Retry never stops.");
        assert_eq!(
            found[0].text,
            "**F1 — major.** Retry never stops.\nIt loops."
        );
        assert_eq!(found[0].severity, "major");
        assert_eq!(found[1].title, "F2: a nit (minor)");
        assert_eq!(found[1].severity, "minor");
        assert_eq!(found[2].text, "F10. Third\nF2x is no finding");
        assert_eq!(found[2].severity, "major", "the stated verdict's");
    }

    #[test]
    fn an_explicit_severity_marker_wins_over_the_first_severity_word() {
        for (line, want) in [
            ("F1: minor version upgrade loses state (major)", "major"),
            ("F1: minor version upgrade loses state [blocker]", "blocker"),
            ("F1: minor version upgrade, severity: info", "info"),
            ("F1: minor version upgrade (see notes)", "blocker"),
            ("F1: credential info leaks into the turn log", "blocker"),
            ("F1: no word at all", "blocker"),
            // The heading's severity wins over a marker in the prose.
            ("**F1 — major.** Retry never stops (minor).", "major"),
            ("F1 (minor): a [major] point", "minor"),
            ("F1 — major, R1. Also severity: minor", "major"),
            // Mismatched delimiters are no marker.
            ("F1: a version [major) upgrade, severity: minor", "minor"),
            ("F1: a version (major] upgrade", "blocker"),
        ] {
            assert_eq!(findings(line, "blocker")[0].severity, want, "{line}");
        }
    }

    #[test]
    fn a_long_title_is_cut_at_a_character_boundary_and_the_text_kept_whole() {
        let line = format!("F1 {}", "é".repeat(300));
        let found = &findings(&line, "major")[0];
        assert!(found.title.len() <= TITLE_MAX);
        assert!(found.title.starts_with("F1 é"));
        assert_eq!(found.text, line);
    }

    /// FINDINGSIMPORT review 2: a review 2 audit's table rows and
    /// disposition lines open no finding; its new finding does.
    #[test]
    fn a_review_2_audit_opens_only_its_new_findings() {
        let reply = "Verdict: major\n\n\
            | id | disposition | detail |\n\
            | F1 | fixed | abc123 |\n\
            | F2 | deferred | a title |\n\n\
            F1 fixed: real, verified at abc123.\n\
            **F2 — deferred.** Moot now.\n\
            - F3 contested: the worker disagrees.\n\
            F4 verified.\n\n\
            **F5 — minor, R1.** The fallback takes a prose word.\n\
            It stores `info`.\n\
            | F5 | new | |\n\
            After the table.\n\
            F6: real problem in X.\n";
        let found = findings(reply, "major");
        let labels: Vec<&str> = found.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["F5", "F6"], "`real` is no disposition: {found:#?}");
        assert_eq!(found[0].severity, "minor");
        assert_eq!(
            found[0].text,
            "**F5 — minor, R1.** The fallback takes a prose word.\nIt stores `info`.",
            "an audit line ends the finding before it"
        );
    }

    #[test]
    fn a_reply_with_no_f_line_lists_none() {
        assert!(findings("Verdict: minor\n\nA nit.\n", "minor").is_empty());
    }
}
