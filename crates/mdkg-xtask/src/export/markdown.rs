//! The local links of a Markdown file: a conservative release check, not a
//! CommonMark renderer. Raw HTML blocks and ambiguous container continuations
//! are refused for review ([`Review`]). Positions are character offsets.
//!
//! `html_unescape` decodes numeric references and the common named ones
//! (`amp`, `lt`, `gt`, `quot`, `apos`, `nbsp`); any other named reference is
//! left as written, so a target holding one can only fail to resolve.

mod links;

pub(crate) use links::links;
use links::{find, unfinished_code};

/// Text the scan refuses to judge: where, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Review {
    pub pos: usize,
    pub reason: &'static str,
}

/// One prose line of a block: where it starts, and its text.
pub(crate) type Line = (usize, Vec<char>);

fn review(pos: usize, reason: &'static str) -> Review {
    Review { pos, reason }
}

/// Whitespace as Python's `str.isspace` defines it.
pub(crate) fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Word character as Python's `\w` defines it.
pub(crate) fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Offset just past the line ending starting from `start`, matching Python's
/// `str.splitlines(keepends=True)`.
pub(crate) fn next_line_end(text: &[char], start: usize) -> usize {
    let mut i = start;
    while i < text.len() {
        let end = match text[i] {
            '\r' if text.get(i + 1) == Some(&'\n') => Some(i + 2),
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => Some(i + 1),
            _ => None,
        };
        if let Some(end) = end {
            return end;
        }
        i += 1;
    }
    text.len()
}

/// Split lines keeping line endings, matching Python's `str.splitlines(keepends=True)`.
fn lines(text: &[char]) -> Vec<&[char]> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let end = next_line_end(text, start);
        out.push(&text[start..end]);
        start = end;
    }
    out
}

pub(crate) fn starts(s: &[char], at: usize, with: &str) -> bool {
    with.chars()
        .enumerate()
        .all(|(n, c)| s.get(at + n) == Some(&c))
}

fn spaces(s: &[char], at: usize, most: usize) -> usize {
    let mut i = at;
    while i - at < most && s.get(i) == Some(&' ') {
        i += 1;
    }
    i
}

fn leading_spaces(s: &[char]) -> usize {
    s.iter().take_while(|c| **c == ' ').count()
}

fn blank_text(s: &[char]) -> bool {
    s.iter().all(|c| py_space(*c))
}

/// End of slice, or just before a final newline.
fn at_end(s: &[char], i: usize) -> bool {
    i == s.len() || (i + 1 == s.len() && s[i] == '\n')
}

/// ` {0,3}>[ \t]?`: the marker's length.
fn quote(s: &[char]) -> Option<usize> {
    let i = spaces(s, 0, 3);
    if s.get(i) != Some(&'>') {
        return None;
    }
    Some(i + 1 + usize::from(matches!(s.get(i + 1), Some(' ' | '\t'))))
}

/// ` {0,3}(F{n,})[ \t]*\r?\n?$`: a fence's close.
pub(crate) fn closes_fence(s: &[char], fence: &[char]) -> bool {
    closes(s, fence)
}

/// ` {0,3}(F{n,})[ \t]*\r?\n?$`: a fence's close.
fn closes(s: &[char], fence: &[char]) -> bool {
    let mut i = spaces(s, 0, 3);
    let run = s[i..].iter().take_while(|c| **c == fence[0]).count();
    if run < fence.len() {
        return false;
    }
    i += run;
    while matches!(s.get(i), Some(' ' | '\t')) {
        i += 1;
    }
    if s.get(i) == Some(&'\r') {
        i += 1;
    }
    if s.get(i) == Some(&'\n') {
        i += 1;
    }
    at_end(s, i)
}

/// ` {0,3}(?:[-+*]|[0-9]{1,9}[.)])[ \t]+`: a list item marker's length.
fn item(s: &[char]) -> Option<usize> {
    let mut i = spaces(s, 0, 3);
    match s.get(i) {
        Some('-' | '+' | '*') => i += 1,
        _ => {
            let digits = s[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            if !(1..=9).contains(&digits) || !matches!(s.get(i + digits), Some('.' | ')')) {
                return None;
            }
            i += digits + 1;
        }
    }
    let gap = s[i..]
        .iter()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .count();
    (gap > 0).then_some(i + gap)
}

/// ` {0,3}(`{3,}|~{3,})(.*)`: a fence opening, and the rest of its line.
fn fence_open(s: &[char]) -> Option<(Vec<char>, Vec<char>)> {
    let i = spaces(s, 0, 3);
    let c = *s.get(i).filter(|c| matches!(c, '`' | '~'))?;
    let run = s[i..].iter().take_while(|x| **x == c).count();
    if run < 3 {
        return None;
    }
    let rest = s[i + run..].iter().take_while(|x| **x != '\n').copied();
    Some((vec![c; run], rest.collect()))
}

const HTML_BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "div",
    "dl",
    "fieldset",
    "figure",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "iframe",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "script",
    "section",
    "style",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "tr",
    "ul",
];

/// ` {0,3}(?:<[!?]|</?(?:address|...|ul)\b)`, ignoring case.
fn html_block(s: &[char]) -> bool {
    let mut i = spaces(s, 0, 3);
    if s.get(i) != Some(&'<') {
        return false;
    }
    i += 1;
    if matches!(s.get(i), Some('!' | '?')) {
        return true;
    }
    if s.get(i) == Some(&'/') {
        i += 1;
    }
    HTML_BLOCKS.iter().any(|name| {
        let n = name.chars().count();
        s.len() >= i + n
            && s[i..i + n]
                .iter()
                .zip(name.chars())
                .all(|(a, b)| a.to_ascii_lowercase() == b)
            && !s.get(i + n).is_some_and(|c| word(*c))
    })
}

/// The heading and thematic-break pattern.
fn heading(s: &[char]) -> bool {
    let i = spaces(s, 0, 3);
    match s.get(i) {
        Some('#') => {
            let run = s[i..].iter().take_while(|c| **c == '#').count();
            run <= 6 && (s.get(i + run).is_none_or(|c| py_space(*c)) || at_end(s, i + run))
        }
        Some(c @ ('=' | '-')) => {
            let mut j = i + s[i..].iter().take_while(|x| *x == c).count();
            while matches!(s.get(j), Some(' ' | '\t')) {
                j += 1;
            }
            at_end(s, j)
        }
        Some(c @ ('*' | '_')) => {
            let mut j = i;
            let mut marks = 0;
            while let Some(x) = s.get(j) {
                match x {
                    x if x == c => marks += 1,
                    ' ' | '\t' => {}
                    _ => break,
                }
                j += 1;
            }
            marks >= 3 && at_end(s, j)
        }
        _ => false,
    }
}

/// `\]\(|\]:|<[A-Za-z!/]` anywhere in `s`.
fn link_syntax(s: &[char]) -> bool {
    s.windows(2).any(|w| {
        (w[0] == ']' && matches!(w[1], '(' | ':'))
            || (w[0] == '<' && (w[1].is_ascii_alphabetic() || matches!(w[1], '!' | '/')))
    })
}

#[derive(Default)]
struct BlockParser {
    blocks: Vec<Vec<Line>>,
    current: Vec<Line>,
    fence: Option<Vec<char>>,
    quote_depth: usize,
    comment: bool,
    offset: usize,
    list_indents: Vec<usize>,
}

impl BlockParser {
    fn flush(&mut self) {
        if !self.current.is_empty() {
            self.blocks.push(std::mem::take(&mut self.current));
        }
    }

    fn consume_fence_line(&mut self, line: &[char]) -> bool {
        let Some(open) = self.fence.as_ref() else {
            return false;
        };
        let (mut fence_prefix, mut enclosed) = (0, true);
        for _ in 0..self.quote_depth {
            match quote(&line[fence_prefix..]) {
                Some(n) => fence_prefix += n,
                None => {
                    enclosed = false;
                    break;
                }
            }
        }
        let mut content = &line[fence_prefix..];
        let required: usize = self.list_indents.iter().sum();
        if !blank_text(content) {
            enclosed = enclosed && leading_spaces(content) >= required;
            content = content.get(required..).unwrap_or(&[]);
        }
        if enclosed {
            if closes(content, open) {
                self.fence = None;
            }
            return true;
        }
        self.fence = None;
        false
    }

    fn strip_containers<'a>(&mut self, line: &'a [char]) -> Result<(usize, &'a [char]), Review> {
        let (mut prefix, mut depth) = (0, 0);
        while let Some(n) = quote(&line[prefix..]) {
            prefix += n;
            depth += 1;
        }
        if depth != self.quote_depth {
            if self.comment {
                return Err(review(
                    self.offset,
                    "HTML comment crosses a blockquote boundary",
                ));
            }
            self.flush();
            self.fence = None;
            self.list_indents.clear();
            self.quote_depth = depth;
        }
        let mut content = &line[prefix..];
        if !self.list_indents.is_empty() && !blank_text(content) {
            let indent = leading_spaces(content);
            let (mut consumed, mut kept) = (0, 0);
            for width in &self.list_indents {
                if consumed + width > indent {
                    break;
                }
                consumed += width;
                kept += 1;
            }
            if kept < self.list_indents.len() {
                if self.comment {
                    return Err(review(
                        self.offset + prefix,
                        "HTML comment crosses a list boundary",
                    ));
                }
                self.flush();
                self.fence = None;
                self.list_indents.truncate(kept);
            }
            prefix += consumed;
            content = &content[consumed..];
        }
        Ok((prefix, content))
    }

    fn strip_comments(&mut self, prefix: usize, content: &[char]) -> Result<Vec<char>, Review> {
        let mut chars = content.to_vec();
        let mut pos = 0;
        while pos < content.len() {
            if self.comment {
                let end = find(content, pos, "-->").map_or(content.len(), |e| e + 3);
                for c in &mut chars[pos..end] {
                    if *c != '\n' {
                        *c = ' ';
                    }
                }
                self.comment = !content[pos..end].ends_with(&['-', '-', '>']);
                pos = end;
            } else if starts(content, pos, "<!--") {
                let mut before: Vec<char> =
                    self.current.iter().flat_map(|(_, l)| l.clone()).collect();
                before.extend_from_slice(&content[..pos]);
                if unfinished_code(&before) {
                    return Err(review(
                        self.offset + prefix + pos,
                        "comment after an unfinished inline-code delimiter",
                    ));
                }
                if link_syntax(&before) {
                    return Err(review(
                        self.offset + prefix + pos,
                        "comment mixed with link or HTML syntax",
                    ));
                }
                self.comment = true;
            } else if content[pos] == '\\' {
                pos += 2;
            } else {
                pos += 1;
            }
        }
        Ok(chars)
    }

    fn process_line(&mut self, line: &[char]) -> Result<(), Review> {
        if self.consume_fence_line(line) {
            return Ok(());
        }
        let (mut prefix, mut content) = self.strip_containers(line)?;
        if (starts(content, 0, "    ") || starts(content, 0, "\t"))
            && self.current.is_empty()
            && !self.comment
        {
            return Ok(());
        }
        if starts(content, 0, "\t") && !self.comment {
            return Err(review(
                self.offset + prefix,
                "tab-indented paragraph continuation; use spaces",
            ));
        }
        if let Some(n) = item(content).filter(|_| !self.comment) {
            self.flush();
            self.list_indents.push(n);
            prefix += n;
            content = &content[n..];
        }
        if let Some((open, rest)) = fence_open(content).filter(|_| !self.comment)
            && (open[0] != '`' || !rest.contains(&'`'))
        {
            self.flush();
            self.fence = Some(open);
            return Ok(());
        }
        let chars = self.strip_comments(prefix, content)?;
        if html_block(&chars) {
            return Err(review(
                self.offset + prefix,
                "raw HTML block; use Markdown or review its links explicitly",
            ));
        }
        if blank_text(&chars) {
            self.flush();
        } else {
            let head = heading(&chars);
            if head {
                self.flush();
            }
            self.current.push((self.offset + prefix, chars));
            if head {
                self.flush();
            }
        }
        Ok(())
    }
}

/// The prose blocks of `text`, with their lines' offsets: code never joins a block.
pub(crate) fn blocks(text: &[char]) -> Result<Vec<Vec<Line>>, Review> {
    let mut parser = BlockParser::default();
    for line in lines(text) {
        parser.process_line(line)?;
        parser.offset += line.len();
    }
    parser.flush();
    Ok(parser.blocks)
}
