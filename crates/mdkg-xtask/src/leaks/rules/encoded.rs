//! Escape-decoded, hex-encoded and Base64-encoded matching for leak rules
//! with `normalize_escapes = true`.
//!
//! Decodes percent escapes (`%XX`), backslash escapes (`\xNN`, `\uNNNN`,
//! octal `\0`..`\777`) across both single lines and bounded multiline windows,
//! ASCII hex runs, single-line standard/URL-safe Base64 tokens (including
//! separator-delimited segments), and 64/76-column wrapped Base64 blocks before
//! checking rule word boundaries.
//!
//! Standalone row-level Base64 findings are always kept unless explicit PEM
//! (`-----BEGIN ...-----` .. `-----END ...-----`) or MIME
//! (`Content-Transfer-Encoding: base64`) framing establishes that consecutive
//! rows belong to one wrapped payload.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::views::normalized;
use super::{Folded, Rule, line_texts};

const MAX_DECODE_PASSES: usize = 8;
const SPLIT_SPAN: usize = 24;

/// One encoded or escape-decoded match: `(first_line, last_line, rule_index)`
/// where line numbers are 1-based inclusive and `rule_index` indexes `rules`.
pub(super) type EncodedHit = (usize, usize, usize);

/// Whether `b` can be the leading UTF-8 byte of `target` (including folded
/// Unicode equivalents when `ci` is true).
fn byte_starts_char(b: u8, target: u8, ci: bool) -> bool {
    if ci {
        if b.eq_ignore_ascii_case(&target) {
            return true;
        }
        match target.to_ascii_lowercase() {
            b'k' => b == 0xE2, // U+212A (E2 84 AA)
            b's' => b == 0xC5, // U+017F (C5 BF)
            b'i' => b == 0xC4, // U+0130 (C4 B0), U+0131 (C4 B1)
            _ => false,
        }
    } else {
        b == target
    }
}

/// Fast exact byte-level pre-filter: returns `false` only when `bytes` cannot
/// possibly contain a UTF-8 match of `rule` (including Unicode case folding).
fn rule_seed_in(bytes: &[u8], rule: &Rule) -> bool {
    let p = rule.pattern.as_bytes();
    if !rule.pattern.is_ascii() || p.len() < 2 {
        return true;
    }
    if bytes.len() < p.len() {
        return false;
    }
    let ci = rule.case_insensitive;
    let (p0, p1) = (p[0], p[1]);
    let limit = bytes.len() - p.len();
    for i in 0..=limit {
        let b = bytes[i];
        if !byte_starts_char(b, p0, ci) {
            continue;
        }
        let step = if b < 0x80 {
            1
        } else if b == 0xE2 {
            3
        } else {
            2
        };
        if bytes
            .get(i + step)
            .is_some_and(|&next| byte_starts_char(next, p1, ci))
        {
            return true;
        }
    }
    false
}

/// Fast pre-filter across all active escape rules.
fn might_match_any(bytes: &[u8], rules: &[(usize, &Rule)]) -> bool {
    rules.iter().any(|&(_, rule)| rule_seed_in(bytes, rule))
}

/// Scans `text` for encoded or escaped matches of `rules` (pairs of
/// `(rule_index, &Rule)` where each rule has `normalize_escapes == true`).
/// Returns `(first_line, last_line, rule_index)` hits to be routed through
/// exact-line `[[allow]]` exception handling. `starts` is `text`'s
/// [`super::line_starts`], so line numbers agree with direct matching.
pub(super) fn scan_encoded(
    text: &str,
    starts: &[usize],
    rules: &[(usize, &Rule)],
) -> Vec<EncodedHit> {
    if rules.is_empty() {
        return Vec::new();
    }
    let lines = line_texts(text, starts);
    let framed = explicit_base64_frames(&lines);
    let mut hits = Vec::new();

    // Bounded multiline escape decoding (e.g. `"\x7a\x6f" +\n"\x72\x62\x6c\x61\x78"`).
    scan_multiline_escaped(&lines, rules, &mut hits);

    let mut first = 0;
    while first < lines.len() {
        let (count, wrapped_hits) = wrapped(&lines[first..], rules).unwrap_or((1, Vec::new()));
        let group = &lines[first..first + count];
        let is_framed = count > 1 && framed[first..first + count].iter().all(|&f| f);
        if !wrapped_hits.is_empty() {
            for &rule_idx in &wrapped_hits {
                hits.push((first + 1, first + count, rule_idx));
            }
        }
        for (i, line) in group.iter().enumerate() {
            let line_no = first + i + 1;
            if line.contains(['%', '\\']) {
                scan_escaped_line(line_no, line, rules, &mut hits);
            }
            scan_hex_runs(line_no, line, rules, &mut hits);
            let suppress_row =
                wrapped_hits.is_empty() && is_framed && fold_completes_word(group, i, rules);
            if !suppress_row && wrapped_hits.is_empty() {
                scan_base64_runs(line_no, line, rules, &mut hits);
            }
        }
        first += count;
    }
    hits
}

/// Marks lines that lie inside an explicit PEM (`-----BEGIN ...-----` ..
/// `-----END ...-----`) or MIME (`Content-Transfer-Encoding: base64`) framed
/// Base64 payload.
fn explicit_base64_frames(lines: &[&str]) -> Vec<bool> {
    let mut framed = vec![false; lines.len()];
    // Once a search finds no END line after some BEGIN, none follows any later
    // BEGIN either: stop searching, so unclosed headers cost one pass in all.
    let mut end_may_follow = true;
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with("-----") {
            if !end_may_follow {
                i += 1;
                continue;
            }
            if let Some(rel_end) = lines[i + 1..].iter().position(|line| {
                let t = line.trim();
                t.starts_with("-----END ") && t.ends_with("-----")
            }) {
                let end = i + 1 + rel_end;
                for slot in &mut framed[i + 1..end] {
                    *slot = true;
                }
                i = end + 1;
                continue;
            }
            end_may_follow = false;
        } else if is_mime_base64_header(trimmed) {
            // Advance through remaining header lines to the blank line separating
            // MIME headers from the base64 body.
            let mut j = i + 1;
            while j < lines.len() && !lines[j].trim().is_empty() {
                j += 1;
            }
            // Skip blank line(s) between header and body.
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() {
                let first_row = row(lines[j]);
                let width = first_row.len();
                if matches!(width, 64 | 76) && !first_row.ends_with('=') && valid_row(first_row) {
                    let mut k = j + 1;
                    while k < lines.len() {
                        let next = row(lines[k]);
                        if next.len() > width || !valid_row(next) {
                            break;
                        }
                        k += 1;
                        if next.len() < width || next.ends_with('=') {
                            break;
                        }
                    }
                    if k > j + 1 {
                        for slot in &mut framed[j..k] {
                            *slot = true;
                        }
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    framed
}

fn is_mime_base64_header(trimmed: &str) -> bool {
    let Some((name, val)) = trimmed.split_once(':') else {
        return false;
    };
    if !name
        .trim()
        .eq_ignore_ascii_case("content-transfer-encoding")
    {
        return false;
    }
    let val = val.split(';').next().unwrap_or("").trim();
    val.eq_ignore_ascii_case("base64")
}

fn split_line_end(line: &str) -> bool {
    let trimmed = line.trim_end_matches([' ', '\t', '\r']);
    if trimmed.ends_with('\\') {
        return true;
    }
    let trimmed_all = trimmed.trim_start_matches([' ', '\t']);
    if matches!(trimmed_all, "+" | ",") {
        return true;
    }
    let before_op = trimmed
        .strip_suffix('+')
        .or_else(|| trimmed.strip_suffix(','))
        .unwrap_or(trimmed);
    let end = before_op.trim_end_matches([' ', '\t']);
    end.ends_with('"') || end.ends_with('\'')
}

fn joins_across_newline(prev: &str, next: &str) -> bool {
    if prev.contains(['%', '\\']) || next.contains(['%', '\\']) {
        return true;
    }
    let next_trimmed = next.trim_start_matches([' ', '\t']);
    if next_trimmed.starts_with('"') || next_trimmed.starts_with('\'') {
        return true;
    }
    if next_trimmed.strip_prefix(['+', ',']).is_some_and(|rest| {
        let r = rest.trim_matches([' ', '\t', '\r']);
        r.is_empty() || r.starts_with('"') || r.starts_with('\'')
    }) {
        let prev_end = prev.trim_end_matches([' ', '\t', '\r']);
        return prev_end.ends_with('"') || prev_end.ends_with('\'');
    }
    false
}

/// Decodes percent and backslash escapes across bounded multiline windows
/// (`SPLIT_SPAN` lines) so split escaped tokens across lines are caught with
/// exact opening-to-closing line ranges.
fn scan_multiline_escaped(lines: &[&str], rules: &[(usize, &Rule)], hits: &mut Vec<EncodedHit>) {
    if lines.len() < 2 {
        return;
    }
    for idx in 0..lines.len() - 1 {
        let first = lines[idx];
        if !first.contains(['%', '\\']) && !split_line_end(first) {
            continue;
        }
        let mut window = String::from(first);
        let mut has_escape = first.contains(['%', '\\']);
        let limit = (idx + SPLIT_SPAN).min(lines.len() - 1);
        let mut single_line_hits: Option<BTreeSet<usize>> = None;
        for end in idx + 1..=limit {
            if !joins_across_newline(lines[end - 1], lines[end]) {
                break;
            }
            window.push('\n');
            window.push_str(lines[end]);
            has_escape |= lines[end].contains(['%', '\\']);
            if !has_escape {
                if !split_line_end(lines[end]) {
                    break;
                }
                continue;
            }
            let win_matches = decoded_window_matches(&window, rules);
            if !win_matches.is_empty() {
                let mut plain_win = BTreeSet::new();
                collect_joined_matches(&window, rules, &mut plain_win);
                let first_hits =
                    single_line_hits.get_or_insert_with(|| decoded_window_matches(first, rules));
                let tail_matches = if end > idx + 1 {
                    decoded_window_matches(&lines[idx + 1..=end].join("\n"), rules)
                } else {
                    decoded_window_matches(lines[end], rules)
                };
                let mut added = false;
                for rule_idx in win_matches {
                    if !plain_win.contains(&rule_idx)
                        && !first_hits.contains(&rule_idx)
                        && !tail_matches.contains(&rule_idx)
                    {
                        hits.push((idx + 1, end + 1, rule_idx));
                        added = true;
                    }
                }
                if added {
                    break;
                }
            }
            if !split_line_end(lines[end]) && !lines[end].contains(['%', '\\']) {
                break;
            }
        }
    }
}

fn decoded_window_matches(window: &str, rules: &[(usize, &Rule)]) -> BTreeSet<usize> {
    let mut matched = BTreeSet::new();
    let mut cur = Cow::Borrowed(window);
    for _ in 0..MAX_DECODE_PASSES {
        let percent = if cur.contains('%') {
            Cow::Owned(crate::export::scan::unquote(&cur))
        } else {
            Cow::Borrowed(cur.as_ref())
        };
        if percent.as_ref() != cur.as_ref() {
            collect_joined_matches(&percent, rules, &mut matched);
        }
        let decoded = backslash_decode(&percent);
        if decoded != cur.as_ref() {
            collect_joined_matches(&decoded, rules, &mut matched);
        }
        if decoded == cur.as_ref() || !decoded.contains(['%', '\\']) {
            break;
        }
        cur = Cow::Owned(decoded);
    }
    matched
}

fn collect_joined_matches(text: &str, rules: &[(usize, &Rule)], out: &mut BTreeSet<usize>) {
    collect_text_matches(text, rules, out);
    let (joined, _) = normalized(text);
    if joined != text {
        collect_text_matches(&joined, rules, out);
    }
}

fn collect_text_matches(text: &str, rules: &[(usize, &Rule)], out: &mut BTreeSet<usize>) {
    let bytes = text.as_bytes();
    if !might_match_any(bytes, rules) {
        return;
    }
    let folded = Folded::new(text);
    for &(rule_idx, rule) in rules {
        if !out.contains(&rule_idx)
            && rule_seed_in(bytes, rule)
            && !rule.spans_in(&folded).is_empty()
        {
            out.insert(rule_idx);
        }
    }
}

fn count_text_matches(text: &str, rules: &[(usize, &Rule)], counts: &mut BTreeMap<usize, usize>) {
    let bytes = text.as_bytes();
    if !might_match_any(bytes, rules) {
        return;
    }
    let folded = Folded::new(text);
    for &(rule_idx, rule) in rules {
        if rule_seed_in(bytes, rule) {
            let n = rule.spans_in(&folded).len();
            if n > 0 {
                let slot = counts.entry(rule_idx).or_insert(0);
                *slot = (*slot).max(n);
            }
        }
    }
}

fn count_hits(hits: &[EncodedHit]) -> BTreeMap<usize, usize> {
    let mut counts = BTreeMap::new();
    for &(_, _, rule_idx) in hits {
        *counts.entry(rule_idx).or_insert(0) += 1;
    }
    counts
}

fn merge_max(dst: &mut BTreeMap<usize, usize>, src: BTreeMap<usize, usize>) {
    for (rule_idx, n) in src {
        let slot = dst.entry(rule_idx).or_insert(0);
        *slot = (*slot).max(n);
    }
}

fn scan_escaped_line(
    line_no: usize,
    line: &str,
    rules: &[(usize, &Rule)],
    hits: &mut Vec<EncodedHit>,
) {
    let mut cur = Cow::Borrowed(line);
    let mut max_text = BTreeMap::new();
    let mut max_hex = BTreeMap::new();
    let mut max_b64 = BTreeMap::new();
    for _ in 0..MAX_DECODE_PASSES {
        let percent = if cur.contains('%') {
            Cow::Owned(crate::export::scan::unquote(&cur))
        } else {
            Cow::Borrowed(cur.as_ref())
        };
        if percent.as_ref() != cur.as_ref() {
            count_text_matches(&percent, rules, &mut max_text);
        }
        let decoded = backslash_decode(&percent);
        if decoded != cur.as_ref() {
            if decoded != percent.as_ref() {
                count_text_matches(&decoded, rules, &mut max_text);
            }
            let (joined, _) = normalized(&decoded);
            if joined != decoded {
                count_text_matches(&joined, rules, &mut max_text);
            }
            let mut hex_hits = Vec::new();
            scan_hex_runs(line_no, &decoded, rules, &mut hex_hits);
            if !hex_hits.is_empty() {
                merge_max(&mut max_hex, count_hits(&hex_hits));
            }
            let mut b64_hits = Vec::new();
            scan_base64_runs(line_no, &decoded, rules, &mut b64_hits);
            if !b64_hits.is_empty() {
                merge_max(&mut max_b64, count_hits(&b64_hits));
            }
        }
        if decoded == cur.as_ref() || !decoded.contains(['%', '\\']) {
            break;
        }
        cur = Cow::Owned(decoded);
    }
    if !max_text.is_empty() {
        let mut base_text = BTreeMap::new();
        count_text_matches(line, rules, &mut base_text);
        let (joined, _) = normalized(line);
        if joined != line {
            count_text_matches(&joined, rules, &mut base_text);
        }
        for (rule_idx, count) in max_text {
            let base = base_text.get(&rule_idx).copied().unwrap_or(0);
            for _ in 0..count.saturating_sub(base) {
                hits.push((line_no, line_no, rule_idx));
            }
        }
    }
    if !max_hex.is_empty() {
        let mut raw_hex = Vec::new();
        scan_hex_runs(line_no, line, rules, &mut raw_hex);
        let base_hex = count_hits(&raw_hex);
        for (rule_idx, count) in max_hex {
            let base = base_hex.get(&rule_idx).copied().unwrap_or(0);
            for _ in 0..count.saturating_sub(base) {
                hits.push((line_no, line_no, rule_idx));
            }
        }
    }
    if !max_b64.is_empty() {
        let mut raw_b64 = Vec::new();
        scan_base64_runs(line_no, line, rules, &mut raw_b64);
        let base_b64 = count_hits(&raw_b64);
        for (rule_idx, count) in max_b64 {
            let base = base_b64.get(&rule_idx).copied().unwrap_or(0);
            for _ in 0..count.saturating_sub(base) {
                hits.push((line_no, line_no, rule_idx));
            }
        }
    }
}

fn backslash_decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('\\') {
        out.push_str(before);
        match escape(after) {
            Some((decoded, end)) => {
                out.push(decoded);
                rest = &after[end..];
            }
            None => {
                out.push('\\');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn escape(after: &str) -> Option<(char, usize)> {
    let digits = |end, base| {
        let digits = after.get(1..end)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u32::from_str_radix(digits, base).ok())
            .flatten()
    };
    let (value, end) = match after.as_bytes().first()? {
        b'x' => (digits(3, 16)?, 3),
        b'u' => (digits(5, 16)?, 5),
        b'0'..=b'7' => {
            let end = after
                .bytes()
                .take(3)
                .take_while(|b| (b'0'..=b'7').contains(b))
                .count();
            (u32::from_str_radix(after.get(..end)?, 8).ok()?, end)
        }
        _ => return None,
    };
    Some((char::from_u32(value).unwrap_or('\u{fffd}'), end))
}

fn matching_rules(bytes: &[u8], rules: &[(usize, &Rule)]) -> Vec<usize> {
    if !might_match_any(bytes, rules) {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        let vbytes = valid.as_bytes();
        if !might_match_any(vbytes, rules) {
            continue;
        }
        let folded = Folded::new(valid);
        for &(rule_idx, rule) in rules {
            if !hits.contains(&rule_idx)
                && rule_seed_in(vbytes, rule)
                && !rule.spans_in(&folded).is_empty()
            {
                hits.push(rule_idx);
            }
        }
    }
    hits
}

fn scan_hex_runs(
    line_no: usize,
    input: &str,
    rules: &[(usize, &Rule)],
    hits: &mut Vec<EncodedHit>,
) {
    let mut cursor = 0;
    while let Some(skip) = input[cursor..].find(|c: char| c.is_ascii_hexdigit()) {
        let start = cursor + skip;
        let run = &input[start..];
        let len = run
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(run.len());
        let token = &run[..len];
        cursor = start + len;
        if token.len() < 8 || !token.len().is_multiple_of(2) {
            continue;
        }
        let bytes: Vec<u8> = (0..token.len())
            .step_by(2)
            .filter_map(|at| u8::from_str_radix(&token[at..at + 2], 16).ok())
            .collect();
        for rule_idx in matching_rules(&bytes, rules) {
            hits.push((line_no, line_no, rule_idx));
        }
    }
}

fn sextet(b: u8) -> Option<u8> {
    Some(match b {
        b'A'..=b'Z' => b - b'A',
        b'a'..=b'z' => b - b'a' + 26,
        b'0'..=b'9' => b - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

fn decode_b64(raw: &str) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(raw.len() / 4 * 3 + 2);
    let (mut tail, mut bits) = (0u16, 0);
    for c in raw.bytes() {
        let Some(value) = sextet(c) else {
            break;
        };
        tail = (tail << 6) | u16::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push((tail >> bits) as u8);
        }
    }
    decoded
}

fn separator(b: u8) -> bool {
    matches!(b, b'/' | b'-' | b'_')
}

fn base64_matches(token: &str, rules: &[(usize, &Rule)]) -> Vec<usize> {
    let bytes = token.as_bytes();
    if token.len() < 6 {
        return Vec::new();
    }
    if !bytes.iter().copied().any(separator) {
        if token.len() % 4 == 1 {
            return Vec::new();
        }
        return matching_rules(&decode_b64(token), rules);
    }
    let mut hits = BTreeSet::new();
    for phase in 0..4 {
        let Some(start) = (phase..bytes.len())
            .step_by(4)
            .find(|&i| i == 0 || separator(bytes[i - 1]))
        else {
            continue;
        };
        let suffix = &token[start..];
        let Some(end) = (6..=suffix.len())
            .rev()
            .find(|&i| i % 4 != 1 && (i == suffix.len() || separator(suffix.as_bytes()[i])))
        else {
            continue;
        };
        aligned_matches(&suffix[..end], rules, &mut hits);
    }
    hits.into_iter().collect()
}

fn aligned_matches(raw: &str, rules: &[(usize, &Rule)], hits: &mut BTreeSet<usize>) {
    let decoded = decode_b64(raw);
    if !might_match_any(&decoded, rules) {
        return;
    }
    let mut offset = 0;
    for chunk in decoded.utf8_chunks() {
        let valid = chunk.valid();
        if might_match_any(valid.as_bytes(), rules) {
            let (mut positions, chars): (Vec<usize>, Vec<char>) = valid.char_indices().unzip();
            positions.push(valid.len());
            let starts_token = |at: usize| {
                let byte = offset + positions[at];
                byte.is_multiple_of(3) && (byte == 0 || separator(raw.as_bytes()[byte / 3 * 4 - 1]))
            };
            let ends_token = |end: usize| {
                let byte = offset + positions[end];
                let encoded_end = (byte * 4).div_ceil(3);
                encoded_end == raw.len() || separator(raw.as_bytes()[encoded_end])
            };
            for &(rule_idx, rule) in rules {
                if rule_seed_in(valid.as_bytes(), rule)
                    && rule.matches_chars(&chars, &starts_token, &ends_token)
                {
                    hits.insert(rule_idx);
                }
            }
        }
        offset += valid.len() + chunk.invalid().len();
    }
}

fn scan_base64_runs(
    line_no: usize,
    input: &str,
    rules: &[(usize, &Rule)],
    hits: &mut Vec<EncodedHit>,
) {
    let is_b64 = |c: char| c.is_ascii() && sextet(c as u8).is_some();
    let mut cursor = 0;
    while let Some(skip) = input[cursor..].find(is_b64) {
        let start = cursor + skip;
        let run = &input[start..];
        let len = run.find(|c: char| !is_b64(c)).unwrap_or(run.len());
        let (token, after) = run.split_at(len);
        let padding = after.bytes().take(2).take_while(|&b| b == b'=').count();
        cursor = start + len + padding;
        for rule_idx in base64_matches(token, rules) {
            hits.push((line_no, line_no, rule_idx));
        }
    }
}

fn row(line: &str) -> &str {
    line.trim_matches([' ', '\t', '\r'])
}

fn valid_row(row: &str) -> bool {
    let data = row.trim_end_matches('=');
    let padding = row.len() - data.len();
    data.len() >= 2
        && data.len() % 4 != 1
        && (padding == 0 || (padding <= 2 && row.len().is_multiple_of(4)))
        && data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}

/// After an explicitly PEM/MIME framed wrapped block misses, suppress a row's
/// isolated match only when adjoining decoded text actually completes a benign
/// word at the fold.
fn fold_completes_word(lines: &[&str], index: usize, rules: &[(usize, &Rule)]) -> bool {
    if lines.len() == 1 {
        return false;
    }
    let raw = row(lines[index]).trim_end_matches('=');
    let mut decoded = decode_b64(raw);
    if matching_rules(&decoded, rules).is_empty() {
        return false;
    }
    if let Some(prev) = index.checked_sub(1).and_then(|i| fold_row(lines[i]))
        && printable(&prev)
        && let Some(&edge) = prev.last().filter(|b| b.is_ascii_alphanumeric())
    {
        decoded.insert(0, edge);
    }
    if let Some(next) = lines.get(index + 1).and_then(|line| fold_row(line))
        && (printable(&next) || starts_with_word_suffix(&next))
        && let Some(&edge) = next.first().filter(|b| b.is_ascii_alphanumeric())
    {
        decoded.push(edge);
    }
    matching_rules(&decoded, rules).is_empty()
        && raw
            .split_once('/')
            .is_none_or(|(_, suffix)| base64_matches(suffix, rules).is_empty())
        && raw
            .rsplit_once('/')
            .is_none_or(|(prefix, _)| base64_matches(prefix, rules).is_empty())
}

fn fold_row(line: &str) -> Option<Vec<u8>> {
    let token = row(line);
    let raw = token.trim_end_matches('=');
    if (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        || (token.len() < 64
            && token.bytes().all(|b| b.is_ascii_alphabetic())
            && (token.bytes().skip(1).all(|b| b.is_ascii_lowercase())
                || token.bytes().all(|b| b.is_ascii_uppercase())))
    {
        return None;
    }
    let last = sextet(*raw.as_bytes().last()?)?;
    if (raw.len() % 4 == 2 && last & 15 != 0) || (raw.len() % 4 == 3 && last & 3 != 0) {
        return None;
    }
    Some(decode_b64(raw))
}

fn printable(bytes: &[u8]) -> bool {
    str::from_utf8(bytes).is_ok_and(|s| !s.chars().any(char::is_control))
}

/// A mixed text/binary fold continuation that begins with a multi-letter ASCII
/// word suffix followed by a space or punctuation delimiter.
fn starts_with_word_suffix(bytes: &[u8]) -> bool {
    let letters = bytes.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    letters >= 2
        && bytes
            .get(letters)
            .is_some_and(|b| *b == b' ' || b.is_ascii_punctuation())
}

/// Length and matching rule indices of one 64/76-column wrapped Base64 block.
fn wrapped(lines: &[&str], rules: &[(usize, &Rule)]) -> Option<(usize, Vec<usize>)> {
    let first = row(lines[0]);
    let width = first.len();
    if !matches!(width, 64 | 76)
        || first.ends_with('=')
        || !valid_row(first)
        || (width == 64 && first.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let mut block = String::new();
    let mut count = 1;
    for next in &lines[1..] {
        let next = row(next);
        if next.len() > width || !valid_row(next) {
            break;
        }
        if count == 1 {
            block.push_str(first);
        }
        block.push_str(next);
        count += 1;
        if next.len() < width || next.ends_with('=') {
            break;
        }
    }
    if count <= 1 {
        return None;
    }
    let raw = block.trim_end_matches('=');
    let hits = if raw.len() >= 6 && raw.len() % 4 != 1 {
        matching_rules(&decode_b64(raw), rules)
    } else {
        Vec::new()
    };
    Some((count, hits))
}

#[cfg(test)]
mod tests {
    use super::explicit_base64_frames;

    #[test]
    fn many_unclosed_pem_headers_frame_nothing_and_closed_frames_still_count() {
        let begin = "-----BEGIN PLACEHOLDER-----";
        let mut lines = vec![begin; 20_000];
        lines.push("cGxhY2Vob2xkZXI=");
        assert_eq!(explicit_base64_frames(&lines), vec![false; lines.len()]);

        // A closed frame before the unclosed headers is still framed, and
        // the unclosed headers after it frame nothing.
        let mut lines = vec![begin, "row1", "row2", "-----END PLACEHOLDER-----"];
        lines.extend(std::iter::repeat_n(begin, 1_000));
        lines.push("row3");
        let framed = explicit_base64_frames(&lines);
        assert_eq!(framed[..4], [false, true, true, false]);
        assert!(framed[4..].iter().all(|f| !f));

        // Unclosed headers before a closed frame: the first header's search
        // reaches the END, framing everything between, as before.
        let lines = [begin, begin, "row", "-----END PLACEHOLDER-----", "tail"];
        assert_eq!(
            explicit_base64_frames(&lines),
            [false, true, true, false, false]
        );
    }
}
