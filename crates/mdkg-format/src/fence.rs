//! Line-oriented Markdown fences for section anchors and concise packs.

const MAX_DEPTH: usize = 64;

/// What can safely be appended after a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceRecovery {
    /// No closing line is needed.
    Closed,
    /// A genuine closing line including the active container prefixes.
    Unclosed(String),
    /// The 65th container stopped interpretation. Fence state is unknown.
    DepthLimitExceeded,
}

/// CommonMark lines, including their original LF, CRLF or CR for byte ranges.
pub(crate) fn lines_inclusive(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = match text.find(['\r', '\n']) {
            Some(at) if text[at..].starts_with("\r\n") => at + 2,
            Some(at) => at + 1,
            None => text.len(),
        };
        let (line, rest) = text.split_at(end);
        text = rest;
        Some(line)
    })
}

/// CommonMark lines without terminators or an extra line after a final newline.
pub(crate) fn lines(text: &str) -> impl Iterator<Item = &str> {
    lines_inclusive(text).map(|line| line.trim_end_matches(['\r', '\n']))
}

/// A section address must start on the original line within its root margin.
pub fn atx(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    atx_marker(rest)
}

/// Marker syntax after the caller has checked the appropriate margin.
fn atx_marker(text: &str) -> Option<(usize, &str)> {
    let after = text.trim_start_matches('#');
    let level = text.len() - after.len();
    ((1..=6).contains(&level) && (after.is_empty() || after.starts_with([' ', '\t'])))
        .then_some((level, after))
}

#[derive(Debug)]
enum Container {
    // Width is relative to the parent's content column on each new line.
    List { width: usize, empty: bool },
    Quote,
}

#[derive(Debug)]
enum Start {
    Quote,
    List(usize),
    Fence(char, usize),
    Break,
    Prose,
    Indented,
}

/// The first token after matching zero or more container prefixes. Tab stops
/// use absolute columns. A tab can straddle the content column (`base`).
#[derive(Debug)]
struct Cursor<'a> {
    base: usize,
    column: usize,
    text: &'a str,
}

impl<'a> Cursor<'a> {
    fn new(line: &'a str) -> Self {
        let (column, text) = indent(line, 0);
        Self {
            base: 0,
            column,
            text,
        }
    }

    fn in_margin(&self) -> bool {
        self.column <= self.base + 3
    }

    fn advance(&mut self, width: usize) -> usize {
        let end = self.column + width;
        (self.column, self.text) = indent(&self.text[width..], end);
        end
    }

    fn quote(&mut self) {
        let end = self.advance(1);
        // Consume one optional column, even if it is part of a tab.
        self.base = end + usize::from(self.column > end);
    }

    fn matches(&mut self, container: &Container) -> bool {
        match container {
            Container::List { width, .. } => {
                if !self.text.is_empty() && self.column < self.base + width {
                    return false;
                }
                self.base += width;
            }
            Container::Quote => {
                if !self.in_margin() || !self.text.starts_with('>') {
                    return false;
                }
                self.quote();
            }
        }
        true
    }

    fn start(&self, paragraph: bool) -> Start {
        if !self.in_margin() {
            return Start::Indented;
        }
        let text = self.text;
        if text.starts_with('>') {
            return Start::Quote;
        }
        // ATX inside a container ends its paragraph even when the original
        // line has a list or quote prefix and cannot address a section.
        if thematic(text) || atx_marker(text).is_some() || (paragraph && setext(text)) {
            return Start::Break;
        }
        if let Some(width) = item_marker(text, paragraph) {
            return Start::List(width);
        }
        if let Some(marker @ ('`' | '~')) = text.chars().next() {
            let suffix = text.trim_start_matches(marker);
            let width = text.len() - suffix.len();
            if width >= 3 && (marker == '~' || !suffix.contains('`')) {
                return Start::Fence(marker, width);
            }
        }
        Start::Prose
    }
}

/// One scanner per body. At excessive depth, withhold the rest of the body
/// so a nested example cannot be mistaken for operative text.
#[derive(Debug, Default)]
pub struct FenceScanner {
    containers: Vec<Container>,
    open: Option<(char, usize)>,
    in_paragraph: bool,
    depth_exceeded: bool,
}

impl FenceScanner {
    /// Scan one entire body, including its final unterminated line.
    pub fn scan(text: &str) -> Self {
        let mut scanner = Self::default();
        for line in lines(text) {
            scanner.skip_line(line);
        }
        scanner
    }

    /// Yield unfenced Markdown lines. Exhaust this iterator before querying
    /// the final recovery state, even if the output budget is already full.
    pub fn prose<'a>(&mut self, text: &'a str) -> impl Iterator<Item = &'a str> {
        lines(text).filter(move |line| !self.skip_line(line))
    }

    /// Whether a recognized fence still needs a closing line.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// True once a 65th container prevented reliable interpretation.
    pub fn depth_exceeded(&self) -> bool {
        self.depth_exceeded
    }

    /// Query the current state without rescanning. Once the depth limit is
    /// exceeded, no closing line can be inferred, even at end of input.
    pub fn recovery(&self) -> FenceRecovery {
        if self.depth_exceeded {
            return FenceRecovery::DepthLimitExceeded;
        }
        match self.closing_line() {
            Some(line) => FenceRecovery::Unclosed(line),
            None => FenceRecovery::Closed,
        }
    }

    fn closing_line(&self) -> Option<String> {
        let (marker, width) = self.open?;
        let mut line = String::new();
        for container in &self.containers {
            match container {
                Container::List { width, .. } => line.extend(std::iter::repeat_n(' ', *width)),
                Container::Quote => line.push_str("> "),
            }
        }
        line.extend(std::iter::repeat_n(marker, width));
        Some(line)
    }

    /// Feed each untrimmed Markdown line once, in order. Skip delimiters,
    /// code and any suffix whose nesting exceeds the supported depth.
    pub fn skip_line(&mut self, line: &str) -> bool {
        if self.depth_exceeded {
            return true;
        }
        let mut cursor = Cursor::new(line);
        let matched = self
            .containers
            .iter()
            .take_while(|frame| cursor.matches(frame))
            .count();
        if matched == self.containers.len() {
            if let Some((marker, required)) = self.open {
                let suffix = cursor.text.trim_start_matches(marker);
                if cursor.in_margin()
                    && cursor.text.len() - suffix.len() >= required
                    && suffix.trim_matches([' ', '\t']).is_empty()
                {
                    self.open = None;
                }
                return true;
            }
        } else {
            // A lazy paragraph line can omit container prefixes. A new
            // block, a blank or a fence boundary ends the unmatched suffix.
            if self.in_paragraph
                && !cursor.text.is_empty()
                && matches!(cursor.start(false), Start::Prose | Start::Indented)
            {
                return false;
            }
            self.containers.truncate(matched);
            self.open = None;
            self.in_paragraph = false;
        }

        if cursor.text.is_empty() {
            self.in_paragraph = false;
            if let Some(Container::List { empty: true, .. }) = self.containers.last() {
                self.containers.pop();
            }
            return false;
        }
        if let Some(Container::List { empty, .. }) = self.containers.last_mut() {
            *empty = false;
        }
        self.begin(cursor)
    }

    fn begin(&mut self, mut cursor: Cursor<'_>) -> bool {
        loop {
            let start = cursor.start(self.in_paragraph);
            if !matches!(start, Start::Indented) {
                self.in_paragraph = matches!(start, Start::Prose);
            }
            let frame = match start {
                Start::Quote => {
                    cursor.quote();
                    Container::Quote
                }
                Start::List(width) => {
                    let parent = cursor.base;
                    let end = cursor.advance(width);
                    let empty = cursor.text.is_empty();
                    let wide = cursor.column - end >= 5;
                    let width = if empty || wide {
                        end + 1 - parent
                    } else {
                        cursor.column - parent
                    };
                    cursor.base += width;
                    Container::List { width, empty }
                }
                Start::Fence(marker, width) => {
                    self.open = Some((marker, width));
                    return true;
                }
                Start::Prose | Start::Break | Start::Indented => return false,
            };
            if self.containers.len() == MAX_DEPTH {
                self.depth_exceeded = true;
                return true;
            }
            self.containers.push(frame);
            // Five or more padding columns leave indented code after the
            // one-column list padding. No more markers can start here.
            if cursor.text.is_empty() || !cursor.in_margin() {
                return false;
            }
        }
    }
}

/// Tab stops are absolute, even in the padding after a list marker.
fn indent(text: &str, mut column: usize) -> (usize, &str) {
    for (offset, byte) in text.bytes().enumerate() {
        match byte {
            b' ' => column = column.saturating_add(1),
            b'\t' => column = column.saturating_add(4 - column % 4),
            _ => return (column, &text[offset..]),
        }
    }
    (column, "")
}

/// Only an existing paragraph can have a setext underline (§4.3).
fn setext(text: &str) -> bool {
    let Some(marker @ ('=' | '-')) = text.chars().next() else {
        return false;
    };
    text.trim_start_matches(marker)
        .trim_start_matches([' ', '\t'])
        .is_empty()
}

/// CommonMark §4.1 takes precedence over a sequence of list markers.
fn thematic(text: &str) -> bool {
    let Some(marker @ (b'-' | b'*' | b'_')) = text.bytes().next() else {
        return false;
    };
    let mut count = 0usize;
    for byte in text.bytes() {
        if byte == marker {
            count += 1;
        } else if !matches!(byte, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

/// Only nonempty items (unordered, or ordered starting at 1) interrupt prose.
fn item_marker(text: &str, paragraph: bool) -> Option<usize> {
    let digits = text.bytes().take(10).take_while(u8::is_ascii_digit).count();
    match (digits, &text.as_bytes()[digits..]) {
        (0, [b'-' | b'+' | b'*', ..]) | (1..=9, [b'.' | b')', ..]) => {
            let rest = &text[digits + 1..];
            if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
                return None;
            }
            if paragraph
                && (rest.trim_start_matches([' ', '\t']).is_empty()
                    || (digits > 0 && text[..digits].trim_start_matches('0') != "1"))
            {
                return None;
            }
            Some(digits + 1)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_columns() {
        for (item, base) in [
            ("-", 2),
            ("+    ", 2),
            ("*     indented", 2),
            ("-    content", 5),
            ("1.\titem", 4),
            ("  1)\titem", 8),
            ("+ * - item", 6),
            ("123456789. item", 11),
        ] {
            let mut scan = FenceScanner::default();
            let pad = " ".repeat(base);
            assert!(!scan.skip_line(item), "{item:?}");
            assert!(!scan.skip_line(&format!("{pad}    ```")), "{item:?}");
            assert!(scan.skip_line(&format!("{pad}   ```")), "{item:?}");
            assert!(scan.skip_line(""));
            assert!(scan.skip_line(" \t"));
            assert!(scan.skip_line(&format!("{pad}    ```")));
            let close = scan.closing_line().expect("over-indented closer");
            assert_eq!(close, format!("{pad}```"), "{item:?}");
            assert!(scan.skip_line(&close));
            assert!(!scan.is_open());
        }
    }

    #[test]
    fn marker_limits() {
        for item in [
            "-no",
            "+\u{a0}",
            "1)",
            "1.a",
            "1: ",
            "９. ",
            "1234567890. ",
            "    - ",
        ] {
            let mut scan = FenceScanner::default();
            assert!(!scan.skip_line(&format!("{item}~~~")), "{item:?}");
            assert!(!scan.skip_line("    ~~~"), "{item:?}");
        }
    }

    #[test]
    fn thematic_breaks() {
        for rule in ["- - -", "* * *", "- --", "_\t_ _"] {
            let mut scan = FenceScanner::default();
            assert!(!scan.skip_line(rule));
            assert!(!scan.skip_line("    ```"), "{rule:?}");
        }
        assert!(!thematic("- - text"));
        assert!(!thematic("- * -"));
    }

    #[test]
    fn blank_items() {
        for item in ["-", "+ \t", "10.", "1)\t"] {
            let mut scan = FenceScanner::default();
            scan.skip_line(item);
            scan.skip_line(" \t");
            assert!(scan.skip_line("  ~~~"));
            assert_eq!(scan.closing_line().as_deref(), Some("~~~"), "{item:?}");
        }
        let mut scan = FenceScanner::default();
        scan.skip_line("-");
        scan.skip_line("  text");
        scan.skip_line("");
        assert!(scan.skip_line("    ~~~"));
        assert_eq!(scan.closing_line().as_deref(), Some("  ~~~"));
    }

    #[test]
    fn paragraph_interrupts() {
        for item in ["-", "*\t", "2. text", "10) more", "0. item"] {
            let mut scan = FenceScanner::default();
            scan.skip_line("Paragraph");
            scan.skip_line(item);
            assert!(!scan.skip_line("    ~~~"), "{item:?}");
        }
        for item in ["1. text", "01) more", "- item"] {
            let mut scan = FenceScanner::default();
            scan.skip_line("Paragraph");
            scan.skip_line(item);
            assert!(scan.skip_line("    ~~~"), "{item:?}");
        }
        for end in ["", "# Title", "* * *", "~~~\n~~~"] {
            let mut scan = FenceScanner::default();
            for line in lines(&format!("Prose\n{end}\n10. item")) {
                scan.skip_line(line);
            }
            assert!(scan.skip_line("    ```"), "{end:?}");
        }
    }

    #[test]
    fn padding_columns() {
        for pad in ["     ", "\t\t", "\t  "] {
            let mut scan = FenceScanner::default();
            assert!(!scan.skip_line(&format!("-{pad}```")));
            assert!(!scan.skip_line(&format!("-{pad}+ ~~~")));
            assert!(scan.skip_line("  ~~~"));
            assert_eq!(scan.closing_line().as_deref(), Some("  ~~~"));
        }
        for pad in ["    ", "\t "] {
            let mut scan = FenceScanner::default();
            assert!(scan.skip_line(&format!("-{pad}```")));
            assert_eq!(scan.closing_line().as_deref(), Some("     ```"));
        }
    }

    #[test]
    fn setext_boundaries() {
        for underline in ["=", "-", "   === \t", "  --"] {
            let mut scan = FenceScanner::scan(&format!("Title\n{underline}"));
            scan.skip_line("10. item");
            assert!(scan.skip_line("    ```"), "{underline:?}");
        }
        for prose in ["    ===", "\t-", "== =", "-=", "=== text"] {
            let mut scan = FenceScanner::scan(&format!("Title\n{prose}"));
            scan.skip_line("10. item");
            assert!(!scan.skip_line("    ```"), "{prose:?}");
        }
        let mut scan = FenceScanner::scan("-");
        assert!(scan.skip_line("    ```"));
    }

    #[test]
    fn nesting_limit() {
        for marker in ["- ", "> "] {
            let prefix = marker.repeat(64);
            let mut scan = FenceScanner::default();
            assert!(scan.skip_line(&format!("{prefix}~~~")));
            assert!(scan.is_open());
            assert!(!scan.depth_exceeded());
            let close = scan.closing_line().expect("supported depth");
            assert!(scan.skip_line(&close));
            assert!(!scan.is_open());
            assert!(scan.skip_line(&format!("{prefix}{marker}~~~")));
            assert!(scan.depth_exceeded());
            assert!(scan.skip_line("# Hidden"));
            assert_eq!(scan.recovery(), FenceRecovery::DepthLimitExceeded);
        }
    }

    #[test]
    fn line_boundaries() {
        let text = "a\r\nb\rc\n\rδ\r";
        let raw: Vec<_> = lines_inclusive(text).collect();
        assert_eq!(raw, ["a\r\n", "b\r", "c\n", "\r", "δ\r"]);
        assert_eq!(raw.concat(), text);
        assert_eq!(lines(text).collect::<Vec<_>>(), ["a", "b", "c", "", "δ"]);
        assert_eq!(lines("").count(), 0);
    }
}
