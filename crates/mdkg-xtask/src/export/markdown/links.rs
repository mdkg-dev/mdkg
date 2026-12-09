//! The inline half of the Markdown link checker: a block's links, reference
//! definitions, raw HTML `href`/`src`/`poster` attributes, and the escapes
//! and entities in their targets.

use std::collections::HashMap;

use super::{Review, at_end, blocks, py_space, review, starts};

pub(super) fn find(s: &[char], from: usize, what: &str) -> Option<usize> {
    (from..s.len()).find(|i| starts(s, *i, what))
}

const PUNCT: &str = "!\"#$%&'()*+,-./:;<=>?@[]\\^_`{|}~";

/// Backslash escapes, then HTML references.
fn unescape(s: &[char]) -> Vec<char> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == '\\' && s.get(i + 1).is_some_and(|c| PUNCT.contains(*c)) {
            out.push(s[i + 1]);
            i += 2;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    html_unescape(&out)
}

/// `html.unescape`, for numeric references and the common named ones.
pub(super) fn html_unescape(s: &[char]) -> Vec<char> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] != '&' {
            out.push(s[i]);
            i += 1;
            continue;
        }
        if let Some((c, end)) = reference(s, i + 1) {
            out.extend(c);
            i = end;
        } else {
            out.push('&');
            i += 1;
        }
    }
    out
}

fn reference(s: &[char], at: usize) -> Option<(Vec<char>, usize)> {
    if s.get(at) == Some(&'#') {
        let hex = matches!(s.get(at + 1), Some('x' | 'X'));
        let start = at + 1 + usize::from(hex);
        let radix = if hex { 16 } else { 10 };
        let n = s[start..].iter().take_while(|c| c.is_digit(radix)).count();
        if n == 0 {
            return None;
        }
        let digits: String = s[start..start + n].iter().collect();
        let mut end = start + n;
        if s.get(end) == Some(&';') {
            end += 1;
        }
        let c = u32::from_str_radix(&digits, radix)
            .ok()
            .filter(|v| *v != 0)
            .and_then(char::from_u32)
            .unwrap_or('\u{fffd}');
        return Some((vec![c], end));
    }
    let named: [(&str, &str, bool); 6] = [
        ("amp", "&", true),
        ("lt", "<", true),
        ("gt", ">", true),
        ("quot", "\"", true),
        ("apos", "'", false),
        ("nbsp", "\u{a0}", true),
    ];
    named.iter().find_map(|(name, value, legacy)| {
        let end = at + name.len();
        if !starts(s, at, name) {
            return None;
        }
        match s.get(end) == Some(&';') {
            true => Some((value.chars().collect(), end + 1)),
            false => legacy.then(|| (value.chars().collect(), end)),
        }
    })
}

/// A Markdown destination at `pos`: angle-bracketed or balanced bare.
fn destination(s: &[char], mut pos: usize) -> Option<(Vec<char>, usize)> {
    if s.get(pos) == Some(&'<') {
        pos += 1;
        let start = pos;
        while pos < s.len() {
            match s[pos] {
                '\\' if pos + 1 < s.len() => pos += 2,
                '>' => return Some((s[start..pos].to_vec(), pos + 1)),
                '\n' | '<' => return None,
                _ => pos += 1,
            }
        }
        return None;
    }
    let (start, mut depth) = (pos, 0_i64);
    while pos < s.len() {
        let c = s[pos];
        if c == '\\' && pos + 1 < s.len() {
            pos += 2;
            continue;
        }
        if py_space(c) || (c == ')' && depth == 0) {
            break;
        }
        if (c as u32) < 32 || c == '<' {
            return None;
        }
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        pos += 1;
    }
    (depth == 0).then(|| (s[start..pos.min(s.len())].to_vec(), pos))
}

fn title_end(s: &[char], mut pos: usize) -> Option<usize> {
    let open = *s.get(pos).filter(|c| matches!(c, '"' | '\'' | '('))?;
    let closer = if open == '(' { ')' } else { open };
    pos += 1;
    while pos < s.len() {
        if s[pos] == '\\' {
            pos += 2;
            continue;
        }
        if s[pos] == closer {
            return Some(pos + 1);
        }
        if closer == ')' && s[pos] == '(' {
            return None;
        }
        pos += 1;
    }
    None
}

/// A reference label, normalized: unescaped, whitespace collapsed, case folded.
fn label(s: &[char]) -> String {
    let text: String = unescape(s).into_iter().collect();
    let joined = text
        .split(py_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    joined.to_lowercase().replace('ß', "ss")
}

/// `[ \t\r]*(?:\n|$)` at `at`: its end.
fn line_end(s: &[char], at: usize) -> Option<usize> {
    let mut i = at;
    while matches!(s.get(i), Some(' ' | '\t' | '\r')) {
        i += 1;
    }
    match s.get(i) {
        Some('\n') => Some(i + 1),
        _ if at_end(s, i) => Some(i),
        _ => None,
    }
}

/// `\[((?:\\.|[^\[\]\\])+)\]` (with `+`, or `*` when `empty`) at `at`:
/// the label's range and the end.
fn bracketed(s: &[char], at: usize, empty: bool) -> Option<(usize, usize, usize)> {
    if s.get(at) != Some(&'[') {
        return None;
    }
    let mut i = at + 1;
    loop {
        match s.get(i) {
            Some('\\') if s.get(i + 1).is_some_and(|c| *c != '\n') => i += 2,
            Some('[' | '\\') | None => return None,
            Some(']') => break,
            Some(_) => i += 1,
        }
    }
    (empty || i > at + 1).then_some((at + 1, i, i + 1))
}

/// A complete reference definition at the start of `s`: its label, target and end.
fn definition(s: &[char]) -> Option<(String, Vec<char>, usize)> {
    let mut i = 0;
    while matches!(s.get(i), Some(' ' | '\t')) {
        i += 1;
    }
    let (from, to, mut end) = bracketed(s, i, false)?;
    if s.get(end) != Some(&':') {
        return None;
    }
    end += 1;
    while matches!(s.get(end), Some(' ' | '\t')) {
        end += 1;
    }
    if s.get(end) == Some(&'\n') {
        end += 1;
        while matches!(s.get(end), Some(' ' | '\t')) {
            end += 1;
        }
    }
    let name = label(&s[from..to]);
    if name.is_empty() || to - from > 999 {
        return None;
    }
    let (target, after) = destination(s, end)?;
    if target.is_empty() {
        return None;
    }
    let mut tail = after;
    while matches!(s.get(tail), Some(' ' | '\t' | '\r')) {
        tail += 1;
    }
    if tail < s.len() && s[tail] != '\n' {
        let titled = if tail > after {
            title_end(s, tail)?
        } else {
            return None;
        };
        return Some((name, target, line_end(s, titled)?));
    }
    let mut finish = tail + usize::from(tail < s.len());
    let mut start = finish;
    while matches!(s.get(start), Some(' ' | '\t')) {
        start += 1;
    }
    if let Some(titled) = title_end(s, start)
        && let Some(closing) = line_end(s, titled)
    {
        finish = closing;
    }
    Some((name, target, finish))
}

/// The end of the code span opening at `pos`, if it closes.
/// Counts each backtick run once and jumps past non-matching runs (O(n)).
fn code_end(s: &[char], pos: usize) -> Option<usize> {
    let ticks = s[pos..].iter().take_while(|c| **c == '`').count();
    let mut j = pos + ticks;
    while j < s.len() {
        if s[j] != '`' {
            j += 1;
            continue;
        }
        let run = s[j..].iter().take_while(|c| **c == '`').count();
        if run == ticks {
            return Some(j + run);
        }
        j += run;
    }
    None
}

pub(super) fn unfinished_code(s: &[char]) -> bool {
    let mut pos = 0;
    while pos < s.len() {
        match s[pos] {
            '\\' => pos += 2,
            '`' => match code_end(s, pos) {
                Some(end) => pos = end,
                None => return true,
            },
            _ => pos += 1,
        }
    }
    false
}

/// `</?[A-Za-z][A-Za-z0-9-]*(?:\s+(?:[^"'<>]|"[^"]*"|'[^']*')*)?\s*/?>`
/// at `pos`: the tag's end.
fn tag(s: &[char], pos: usize) -> Option<usize> {
    let mut i = pos + 1;
    if s.get(i) == Some(&'/') {
        i += 1;
    }
    if !s.get(i).is_some_and(char::is_ascii_alphabetic) {
        return None;
    }
    i += 1;
    while s
        .get(i)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '-')
    {
        i += 1;
    }
    if s.get(i).is_some_and(|c| py_space(*c)) {
        loop {
            match s.get(i) {
                Some('"' | '\'') => {
                    let q = s[i];
                    match s[i + 1..].iter().position(|c| *c == q) {
                        Some(n) => i += n + 2,
                        None => break,
                    }
                }
                Some('<' | '>') | None => break,
                Some(_) => i += 1,
            }
        }
    }
    while s.get(i).is_some_and(|c| py_space(*c)) {
        i += 1;
    }
    if s.get(i) == Some(&'/') {
        i += 1;
    }
    (s.get(i) == Some(&'>')).then_some(i + 1)
}

/// A start tag's `href`, `src` and `poster` values, with names folded and
/// values unquoted and HTML-unescaped.
fn tag_links(t: &[char]) -> Vec<Vec<char>> {
    if t.get(1) == Some(&'/') {
        return Vec::new();
    }
    let mut i = 1 + t[1..]
        .iter()
        .take_while(|c| !py_space(**c) && !matches!(c, '/' | '>'))
        .count();
    let mut found = Vec::new();
    loop {
        while t.get(i).is_some_and(|c| py_space(*c) || *c == '/') && !starts(t, i, "/>") {
            i += 1;
        }
        if matches!(t.get(i), None | Some('>')) || starts(t, i, "/>") {
            return found;
        }
        let start = i;
        i += 1;
        while t
            .get(i)
            .is_some_and(|c| !py_space(*c) && !matches!(c, '/' | '=' | '>'))
        {
            i += 1;
        }
        let name: String = t[start..i].iter().collect::<String>().to_lowercase();
        let mut j = i;
        while t.get(j).is_some_and(|c| py_space(*c)) {
            j += 1;
        }
        if t.get(j) != Some(&'=') {
            continue;
        }
        while t.get(j) == Some(&'=') {
            j += 1;
        }
        while t.get(j).is_some_and(|c| py_space(*c)) {
            j += 1;
        }
        let value: Vec<char> = match t.get(j) {
            Some(q @ ('"' | '\'')) => {
                let n = t[j + 1..]
                    .iter()
                    .position(|c| c == q)
                    .unwrap_or(t.len() - j - 1);
                let v = t[j + 1..j + 1 + n].to_vec();
                j += n + 2;
                v
            }
            _ => {
                let n = t[j..]
                    .iter()
                    .take_while(|c| !py_space(**c) && **c != '>')
                    .count();
                let v = t[j..j + n].to_vec();
                j += n;
                v
            }
        };
        i = j;
        if matches!(name.as_str(), "href" | "src" | "poster") {
            found.push(html_unescape(&value));
        }
    }
}

/// The links of one prose block, link syntax consumed once: labels are
/// read again, titles and URLs never.
fn inline_links(
    s: &[char],
    refs: &HashMap<String, Vec<char>>,
    positions: &[usize],
    out: &mut Vec<(Vec<char>, usize)>,
) {
    let mut pos = 0;
    while pos < s.len() {
        match s[pos] {
            '\\' => {
                pos += 2;
                continue;
            }
            '`' => {
                pos = code_end(s, pos)
                    .unwrap_or_else(|| pos + s[pos..].iter().take_while(|c| **c == '`').count());
                continue;
            }
            '<' => {
                if let Some(end) = tag(s, pos) {
                    out.extend(
                        tag_links(&s[pos..end])
                            .into_iter()
                            .map(|t| (t, positions[pos])),
                    );
                    pos = end;
                    continue;
                }
            }
            _ => {}
        }
        if s[pos] != '[' {
            pos += 1;
            continue;
        }
        let (mut end, mut depth) = (pos + 1, 1);
        while end < s.len() && depth > 0 {
            match s[end] {
                '\\' => {
                    end += 2;
                    continue;
                }
                '`' => {
                    end = code_end(s, end).unwrap_or_else(|| {
                        end + s[end..].iter().take_while(|c| **c == '`').count()
                    });
                    continue;
                }
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            end += 1;
        }
        if depth > 0 || end > s.len() {
            pos += 1;
            continue;
        }
        let name = &s[pos + 1..end - 1];
        let (mut target, mut finish) = (None, end);
        if s.get(end) == Some(&'(') {
            let mut start = end + 1;
            while s.get(start).is_some_and(|c| py_space(*c)) {
                start += 1;
            }
            if let Some((raw, tail)) = destination(s, start) {
                let mut after = tail;
                while s.get(after).is_some_and(|c| py_space(*c)) {
                    after += 1;
                }
                if after > tail
                    && matches!(s.get(after), Some('"' | '\'' | '('))
                    && let Some(titled) = title_end(s, after)
                {
                    after = titled;
                    while s.get(after).is_some_and(|c| py_space(*c)) {
                        after += 1;
                    }
                }
                if s.get(after) == Some(&')') {
                    target = Some(raw);
                    finish = after + 1;
                }
            }
        }
        if target.is_none() {
            let reference = bracketed(s, end, true);
            let key = match reference {
                Some((from, to, _)) if to > from => label(&s[from..to]),
                _ => label(name),
            };
            if let Some(t) = refs.get(&key) {
                target = Some(t.clone());
                finish = reference.map_or(end, |(_, _, e)| e);
            }
        }
        match target {
            Some(t) => {
                out.push((unescape(&t), positions[pos]));
                inline_links(name, refs, &positions[pos + 1..end - 1], out);
                pos = finish;
            }
            None => pos += 1,
        }
    }
}

/// `^[ \t]*</?[A-Za-z][A-Za-z0-9-]*(?:[ \t\r\n/>])`.
fn html_start(s: &[char]) -> bool {
    let mut i = s.iter().take_while(|c| matches!(c, ' ' | '\t')).count();
    if s.get(i) != Some(&'<') {
        return false;
    }
    i += 1;
    if s.get(i) == Some(&'/') {
        i += 1;
    }
    if !s.get(i).is_some_and(char::is_ascii_alphabetic) {
        return false;
    }
    i += 1;
    while s
        .get(i)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '-')
    {
        i += 1;
    }
    matches!(s.get(i), Some(' ' | '\t' | '\r' | '\n' | '/' | '>'))
}

/// Every link of `text` and where it is: definitions resolved across blocks,
/// then each block read alone.
pub(crate) fn links(text: &[char]) -> Result<Vec<(Vec<char>, usize)>, Review> {
    let mut refs: HashMap<String, Vec<char>> = HashMap::new();
    let mut prose = Vec::new();
    for lines in blocks(text)? {
        let mut body: Vec<char> = lines.iter().flat_map(|(_, l)| l.iter().copied()).collect();
        let mut positions: Vec<usize> = lines
            .iter()
            .flat_map(|(start, l)| (0..l.len()).map(move |i| start + i))
            .collect();
        if html_start(&body) && (lines.len() > 1 || body.contains(&'`')) {
            return Err(review(
                positions[0],
                "HTML block mixed with prose or code; use Markdown",
            ));
        }
        // Consume leading definitions by offset, then drop them in one drain
        // (not one per definition).
        let mut consumed = 0;
        while consumed < body.len() {
            let Some((name, target, end)) = definition(&body[consumed..]) else {
                break;
            };
            refs.entry(name).or_insert(target);
            consumed += end.min(body.len() - consumed);
        }
        body.drain(..consumed);
        positions.drain(..consumed.min(positions.len()));
        if !body.is_empty() {
            prose.push((body, positions));
        }
    }
    let mut out = Vec::new();
    for (body, positions) in &prose {
        inline_links(body, &refs, positions, &mut out);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{code_end, links};

    #[test]
    fn code_end_is_linear_on_long_backtick_runs() {
        // Long mismatched backtick run before a closing single backtick.
        let mut s: Vec<char> = vec!['`'];
        s.extend(std::iter::repeat_n('`', 20_000));
        s.push('x');
        s.push('`');
        assert_eq!(code_end(&s, 0), None);

        // Single backtick, space, long run of 5000 backticks, space, closing single backtick.
        let mut t: Vec<char> = vec!['`', ' '];
        t.extend(std::iter::repeat_n('`', 5_000));
        t.extend([' ', '`']);
        assert_eq!(code_end(&t, 0), Some(t.len()));

        // Markdown link scan handles long unclosed backtick run without quadratic blowup.
        let long = format!("text ` {} [missing](gone.md)\n", "`".repeat(20_000));
        let chars: Vec<char> = long.chars().collect();
        let found = links(&chars).expect("links parse");
        assert_eq!(found.len(), 1);
    }
}
