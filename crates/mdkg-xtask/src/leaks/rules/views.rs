/// `text` with the seams of a split string taken out, and for each byte
/// of the result the offset of the byte it came from. Taken out: a control
/// escape (a backslash and `n`, `r`, `t`, `f`, `v` or `0`, not followed by
/// a digit), a backslash at a line's end with the next line's indentation,
/// the seam of two joined string literals (`"a" "b"`, `"a" + "b"`,
/// `"a", "b"`, `'a' + 'b'`, on one line or across one line break each
/// side), and a line break with the next line's indentation.
pub fn normalized(text: &str) -> (String, Vec<usize>) {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut map = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = seam(b, i) {
            i = end;
            continue;
        }
        out.push(b[i]);
        map.push(i);
        i += 1;
    }
    // Only ASCII bytes are ever taken out, so what's left is still UTF-8.
    (String::from_utf8_lossy(&out).into_owned(), map)
}

/// Where the seam starting at `i` ends, if one does.
fn seam(b: &[u8], i: usize) -> Option<usize> {
    let blanks = |mut j: usize| {
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
            j += 1;
        }
        j
    };
    let newline = |j: usize| match (b.get(j), b.get(j + 1)) {
        (Some(b'\n'), _) => Some(j + 1),
        (Some(b'\r'), Some(b'\n')) => Some(j + 2),
        (Some(b'\r'), _) => Some(j + 1),
        _ => None,
    };
    // Blanks, and at most one line break with the blanks after it.
    let gap = |j: usize| {
        let j = blanks(j);
        newline(j).map_or(j, blanks)
    };
    match b[i] {
        b'\\' => {
            let next = *b.get(i + 1)?;
            if b"nrtfv0".contains(&next) && !b.get(i + 2).is_some_and(u8::is_ascii_digit) {
                return Some(i + 2);
            }
            newline(i + 1).map(blanks)
        }
        b'\n' | b'\r' => newline(i).map(blanks),
        b'"' => {
            // `"a" "b"`, `"a" + "b"` or `"a", "b"`.
            let mut j = gap(i + 1);
            if matches!(b.get(j), Some(b'+' | b',')) {
                j = gap(j + 1);
            }
            (b.get(j) == Some(&b'"')).then_some(j + 1)
        }
        b'\'' => {
            // `'a' + 'b'`.
            let j = gap(i + 1);
            if b.get(j) != Some(&b'+') {
                return None;
            }
            let j = gap(j + 1);
            (b.get(j) == Some(&b'\'')).then_some(j + 1)
        }
        _ => None,
    }
}

use super::{Folded, Rule, build_folded};

/// A transformed view, with the source offsets of its bytes. A collapsed
/// space may cover more than one source byte.
pub(super) struct View {
    text: String,
    folded: String,
    deltas: Vec<(usize, usize)>,
    starts: Vec<usize>,
    spaces: Vec<(usize, usize)>,
}

impl View {
    pub(super) fn new(text: String, starts: Vec<usize>) -> Self {
        let (folded, deltas) = build_folded(&text);
        Self {
            text,
            folded,
            deltas,
            starts,
            spaces: Vec::new(),
        }
    }

    pub(super) fn spans(&self, rule: &Rule) -> impl Iterator<Item = (usize, usize)> + '_ {
        let view = Folded::borrowed(&self.text, &self.folded, &self.deltas);
        rule.spans_in(&view).into_iter().map(|(start, end)| {
            let last = end - 1;
            let end = match self.spaces.binary_search_by_key(&last, |&(index, _)| index) {
                Ok(index) => self.spaces[index].1,
                Err(_) => self.starts[last] + 1,
            };
            (self.starts[start], end)
        })
    }
}

/// Treat whitespace, string seams and line-leading comment markers as
/// spaces. Comment markers inside a line remain literal text.
pub(super) fn collapsed(text: &str) -> View {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut starts = Vec::with_capacity(bytes.len());
    let mut spaces = Vec::new();
    let mut leading = true;
    let mut gap = None;
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let separator = if bytes[at].is_ascii_whitespace() || bytes[at] == b'\x0b' {
            Some(at + 1)
        } else if leading && rest.starts_with(b"//") {
            Some(
                at + if rest.starts_with(b"///") || rest.starts_with(b"//!") {
                    3
                } else {
                    2
                },
            )
        } else if leading && matches!(bytes[at], b'#' | b'*') {
            Some(at + 1)
        } else if rest.starts_with(b"\\") && rest.get(1).is_some_and(|b| b"nrtfv0".contains(b)) {
            Some(at + 2)
        } else {
            seam(bytes, at)
        };
        if let Some(end) = separator {
            gap.get_or_insert(at);
            leading |= bytes[at..end].iter().any(|b| matches!(b, b'\r' | b'\n'));
            at = end;
            continue;
        }
        if let Some(start) = gap.take() {
            spaces.push((out.len(), at));
            starts.push(start);
            out.push(b' ');
        }
        leading = false;
        starts.push(at);
        out.push(bytes[at]);
        at += 1;
    }
    if let Some(start) = gap {
        spaces.push((out.len(), at));
        starts.push(start);
        out.push(b' ');
    }
    let mut view = View::new(String::from_utf8_lossy(&out).into_owned(), starts);
    view.spaces = spaces;
    view
}
