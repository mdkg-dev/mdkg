//! Binary-bytes leak scan: catches embedded host toolchain paths
//! (`/Users/<user>/.cargo`, `/home/<user>/.cargo`, `/Users/<user>/.rustup`,
//! `/home/<user>/.rustup`, Windows case/separator variants, and UTF-8
//! usernames) and direct matches of private rules inside a candidate
//! executable's UTF-8 and UTF-16 string runs.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use super::LeakError;
use super::rules::{Finding, Folded, Kind, Rule, Rules};

/// The largest binary file this scan reads (256 MiB).
pub const MAX_BINARY: usize = 256 << 20;

/// Built-in rule id for an embedded Cargo home path.
pub const RULE_EMBEDDED_CARGO: &str = "binary.embedded_cargo_path";
/// Built-in rule id for an embedded Rustup toolchain path.
pub const RULE_EMBEDDED_RUSTUP: &str = "binary.embedded_rustup_path";

const MIN_TEXT_RUN: usize = 10;

/// The fewest characters a run needs before private rules apply to it,
/// unless it is a whole string (see [`scan_bytes`]). About 37% of random
/// bytes are printable, so eight in a row turn up at about 3.5e-4 of
/// offsets, while a compiler packs string literals into much longer runs.
pub const MIN_STRING_RUN: usize = 8;
/// The most characters of one run held and scanned at a time.
pub const WINDOW: usize = 64 << 10;
/// The characters consecutive windows share, so a match cut by one window's
/// end is whole in the next.
pub const OVERLAP: usize = 4096;
/// Characters read on each side of a short rule's match to judge whether
/// it sits in text.
const CONTEXT: usize = 8;
/// Characters at a window's cut edge where a match is left to the window
/// that sees past the cut: neither its word edges nor its context may
/// cross a cut.
const EDGE: usize = CONTEXT + 1;
/// Bytes (UTF-16 units) past a run's NUL that, each NUL or ASCII text,
/// make that end of the run a string end.
pub const NEIGHBOURHOOD: usize = 4;
/// Bytes (UTF-16 units) past a run's NUL that, each NUL or a control
/// character (below 0x20), make that end of the run a string end: a record's
/// metadata after its string.
pub const CONTROL_NEIGHBOURHOOD: usize = 2;

/// Reads `bin` (bounded by [`MAX_BINARY`]) and scans its embedded strings.
pub fn scan_file(rules: &Rules, bin: &Path) -> Result<Vec<Finding>, LeakError> {
    scan_file_as(rules, bin, format!("{} (binary)", bin.display()))
}

/// [`scan_file`], its findings and errors naming `surface`.
pub fn scan_file_as(rules: &Rules, bin: &Path, surface: String) -> Result<Vec<Finding>, LeakError> {
    let mut bytes = Vec::new();
    std::fs::File::open(bin)
        .and_then(|f| f.take(MAX_BINARY as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| LeakError::Unreadable {
            surface: surface.clone(),
            why: e.to_string(),
        })?;
    if bytes.len() > MAX_BINARY {
        return Err(LeakError::Unreadable {
            surface,
            why: format!("over {MAX_BINARY} bytes"),
        });
    }
    Ok(scan_bytes(rules, &surface, &bytes))
}

/// Scans raw UTF-8 (including ASCII) and UTF-16 for host/toolchain paths and
/// all configured patterns. Apply word boundaries and case folding as for
/// source text, without source-line exceptions or escape decoding. A
/// finding names a private rule as `#N`, its place in the rules file, and
/// never by its id, which may spell a pattern in another case.
///
/// Rules apply to string runs: printable ASCII, tab, CR and LF, or complete
/// non-control UTF-8 characters (an invalid or lone byte ends a run), and
/// the same characters decoded from UTF-16. One end of a run is a *string
/// end* when it is the data's edge, or a NUL whose next [`NEIGHBOURHOOD`]
/// bytes (units) outward are each NUL or ASCII text, as in a table of C
/// strings, or whose next [`CONTROL_NEIGHBOURHOOD`] are each NUL or a
/// control character, as in a record's metadata; unlike machine code.
///
/// A run with two string ends is a *whole string*, except when it is shorter
/// than [`MIN_STRING_RUN`] and both ends are NULs followed outward by
/// [`NEIGHBOURHOOD`] more NULs each. This can hide aligned or isolated
/// short C and wide strings. For ASCII text, at least 5 NUL bytes on each
/// side suffice. For the same text in UTF-16, at least 11 NUL bytes on
/// each side of the nonzero bytes cover both alignments.
///
/// This exclusion covers zero-padded 64-bit addends in ELF RELA records.
/// It does not cover layouts such as Mach-O chained-fixup pointers with
/// nonzero high bytes in the padding. A chance match there still fails
/// the release gate and requires manual triage.
///
/// An all-ASCII run of at least [`MIN_STRING_RUN`] characters
/// bounded by NULs or the data's edges is a whole string whatever lies
/// beyond them. Every rule applies anywhere in a whole string, with only
/// its own word edges.
///
/// Any other run takes rules when it has at least [`MIN_STRING_RUN`]
/// characters. A rule shorter than [`MIN_STRING_RUN`] also needs there, so
/// machine code doesn't spell it by chance:
///
/// - the run to be text: at least [`MIN_STRING_RUN`] characters, at least
///   half of them lowercase letters or spaces;
/// - on each edge its kind checks (both for a substring rule), either a
///   string end right beside the match, or a space, tab, CR, LF or ASCII
///   punctuation character beside it that starts text: at least half of the
///   [`CONTEXT`] characters from it outward are lowercase letters or
///   spaces, or they reach a string end.
///
/// Each run is held and scanned in overlapping windows of at most [`WINDOW`]
/// characters.
pub fn scan_bytes(rules: &Rules, surface: &str, bytes: &[u8]) -> Vec<Finding> {
    let mut scan = Scan::new(rules);
    let mut at = 0;
    for chunk in bytes.utf8_chunks() {
        for (offset, ch) in chunk.valid().char_indices() {
            let pos = at + offset;
            if is_run_char(ch) {
                scan.push(ch, || {
                    let before = &bytes[..pos];
                    Bound::new(
                        before.last().copied().map(u16::from),
                        before.iter().rev().skip(1).copied().map(u16::from),
                    )
                });
            } else {
                scan.end_run(Bound::new(
                    Some(u16::from(bytes[pos])),
                    bytes[pos + 1..].iter().copied().map(u16::from),
                ));
            }
        }
        at += chunk.valid().len();
        if !chunk.invalid().is_empty() {
            scan.end_run(Bound::OTHER);
        }
        at += chunk.invalid().len();
    }
    scan.end_run(Bound::EDGE);
    // An executable may store wide strings at odd offsets and without a BOM.
    for bytes in [bytes, bytes.get(1..).unwrap_or_default()] {
        scan_utf16(bytes, u16::from_le_bytes, &mut scan);
        scan_utf16(bytes, u16::from_be_bytes, &mut scan);
    }
    if scan.builtin.is_empty() && scan.found.is_empty() {
        return Vec::new();
    }
    let surface = rules.sanitize_surface(surface);
    let builtin = scan.builtin.into_iter().map(str::to_owned);
    let private = scan
        .found
        .into_iter()
        .map(|index| format!("#{}", index + 1));
    builtin
        .chain(private)
        .map(|rule| Finding {
            surface: surface.clone(),
            line: 1,
            rule,
        })
        .collect()
}

fn scan_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16, scan: &mut Scan<'_>) {
    let units = bytes.len() / 2;
    let at = |i: usize| unit([bytes[2 * i], bytes[2 * i + 1]]);
    let mut i = 0;
    while i < units {
        let first = at(i);
        let next = (i + 1 < units).then(|| at(i + 1));
        let decoded = char::decode_utf16(std::iter::once(first).chain(next))
            .next()
            .and_then(Result::ok);
        match decoded {
            Some(ch) if is_run_char(ch) => scan.push(ch, || {
                Bound::new(
                    i.checked_sub(1).map(at),
                    (0..i.saturating_sub(1)).rev().map(at),
                )
            }),
            _ => scan.end_run(Bound::new(Some(first), (i + 1..units).map(at))),
        }
        i += decoded.map_or(1, char::len_utf16);
    }
    scan.end_run(Bound::EDGE);
}

fn is_run_char(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r') || !ch.is_control()
}

/// How one end of a run meets what lies beyond it (see [`scan_bytes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bound {
    /// The data's edge or a NUL.
    nul: bool,
    /// A string end.
    end: bool,
    /// A NUL with a full neighbourhood of NULs beyond it.
    padded: bool,
}

impl Bound {
    const EDGE: Self = Self {
        nul: true,
        end: true,
        padded: false,
    };
    const OTHER: Self = Self {
        nul: false,
        end: false,
        padded: false,
    };

    /// The end made by `terminator` (`None`: the data's edge), given the
    /// bytes or units `beyond` it, outward.
    fn new(terminator: Option<u16>, beyond: impl Iterator<Item = u16> + Clone) -> Self {
        match terminator {
            None => Self::EDGE,
            Some(0) => Self {
                nul: true,
                padded: beyond.clone().take(NEIGHBOURHOOD).eq([0; NEIGHBOURHOOD]),
                end: beyond
                    .clone()
                    .take(NEIGHBOURHOOD)
                    .all(|unit| matches!(unit, 0 | 0x09 | 0x0a | 0x0d | 0x20..=0x7e))
                    || beyond.take(CONTROL_NEIGHBOURHOOD).all(|unit| unit < 0x20),
            },
            Some(_) => Self::OTHER,
        }
    }
}

/// Whether `text`, a whole run of `chars` characters bounded by `left` and
/// `right`, is a whole string (see [`scan_bytes`]).
fn whole(left: Bound, right: Bound, text: &str, chars: usize) -> bool {
    if chars < MIN_STRING_RUN && left.padded && right.padded {
        return false;
    }
    (left.end && right.end) || (left.nul && right.nul && chars >= MIN_STRING_RUN && text.is_ascii())
}

struct Needle<'r> {
    rule: &'r Rule,
    /// The rule's place in the rules file, from 0.
    index: usize,
    text: String,
    /// Shorter than [`MIN_STRING_RUN`]: needs to sit in text.
    short: bool,
}

/// One pass's state: the prepared rules, the current run's window and the
/// rules found so far.
struct Scan<'r> {
    needles: Vec<Needle<'r>>,
    start_bytes: [bool; 256],
    window: usize,
    overlap: usize,
    /// The current run's unscanned tail, at most `window` characters.
    buf: String,
    chars: usize,
    /// Whether a run is open.
    in_run: bool,
    /// How the open run starts.
    left: Bound,
    /// Whether `buf` starts inside the run, after a window cut.
    cut_left: bool,
    builtin: BTreeSet<&'static str>,
    /// Indices of the private rules found.
    found: BTreeSet<usize>,
}

impl<'r> Scan<'r> {
    fn new(rules: &'r Rules) -> Self {
        let mut start_bytes = [false; 256];
        let needles: Vec<_> = rules
            .rules
            .iter()
            .enumerate()
            .map(|(index, rule)| {
                let text = rule.needle();
                rule.mark_start_bytes(&text, &mut start_bytes);
                let short = text.chars().count() < MIN_STRING_RUN;
                Needle {
                    rule,
                    index,
                    text,
                    short,
                }
            })
            .collect();
        // A match must fit in the overlap with room for its edge checks.
        let longest = needles
            .iter()
            .map(|needle| needle.text.chars().count())
            .max()
            .unwrap_or(0);
        let overlap = OVERLAP.max(longest + 2 * EDGE);
        Self {
            needles,
            start_bytes,
            window: WINDOW.max(2 * overlap),
            overlap,
            buf: String::new(),
            chars: 0,
            in_run: false,
            left: Bound::OTHER,
            cut_left: false,
            builtin: BTreeSet::new(),
            found: BTreeSet::new(),
        }
    }

    /// Adds `ch` to the open run, or opens one: `left` says how it starts.
    fn push(&mut self, ch: char, left: impl FnOnce() -> Bound) {
        if !self.in_run {
            self.in_run = true;
            self.left = left();
        }
        self.buf.push(ch);
        self.chars += 1;
        if self.chars == self.window {
            self.scan_window(None);
            let keep = self
                .buf
                .char_indices()
                .nth(self.chars - self.overlap)
                .map_or(self.buf.len(), |(at, _)| at);
            self.buf.drain(..keep);
            self.chars = self.overlap;
            self.cut_left = true;
        }
    }

    /// Closes the open run, if any: `right` says how it ends.
    fn end_run(&mut self, right: Bound) {
        if self.in_run
            && (self.cut_left
                || self.chars >= MIN_STRING_RUN
                || whole(self.left, right, &self.buf, self.chars))
        {
            self.scan_window(Some(right));
        }
        self.buf.clear();
        self.chars = 0;
        self.in_run = false;
        self.cut_left = false;
    }

    /// Scans `buf`; `right` is `None` at a window cut, or how the run
    /// really ends. At a cut, a match within [`EDGE`] characters of it is
    /// left to the overlapping window, which sees its real neighbours.
    fn scan_window(&mut self, right: Option<Bound>) {
        let text = self.buf.as_str();
        let left = (!self.cut_left).then_some(self.left);
        let whole = left
            .zip(right)
            .is_some_and(|(left, right)| whole(left, right, text, self.chars));
        if text.len() >= MIN_TEXT_RUN && text.contains(['/', '\\']) {
            for (id, dotdir) in [
                (RULE_EMBEDDED_CARGO, ".cargo"),
                (RULE_EMBEDDED_RUSTUP, ".rustup"),
            ] {
                if !self.builtin.contains(id)
                    && has_embedded_toolchain_path(text, dotdir, right.is_some())
                {
                    self.builtin.insert(id);
                }
            }
        }
        if !text.bytes().any(|byte| self.start_bytes[usize::from(byte)]) {
            return;
        }
        let lo = if self.cut_left {
            text.char_indices()
                .nth(EDGE)
                .map_or(text.len(), |(at, _)| at)
        } else {
            0
        };
        let hi = if right.is_none() {
            text.char_indices()
                .nth_back(EDGE - 1)
                .map_or(0, |(at, _)| at)
        } else {
            text.len()
        };
        let folded = Folded::new(text);
        let run = Run {
            text,
            left: left.map(|bound| bound.end),
            right: right.map(|bound| bound.end),
            whole,
            texty: OnceCell::new(),
        };
        for needle in &self.needles {
            if self.found.contains(&needle.index) {
                continue;
            }
            let hit = needle
                .rule
                .matching_spans(&folded, &needle.text)
                .any(|(start, end)| {
                    start >= lo
                        && end <= hi
                        && (!needle.short || run.in_text(needle.rule.kind, start, end))
                });
            if hit {
                self.found.insert(needle.index);
            }
        }
    }
}

/// A window of a run, for judging whether a short rule's match sits in
/// text. `left` and `right` are `None` at a window cut, or whether that end
/// of the run is a string end.
struct Run<'t> {
    text: &'t str,
    left: Option<bool>,
    right: Option<bool>,
    /// The window is a whole string.
    whole: bool,
    texty: OnceCell<bool>,
}

impl Run<'_> {
    /// Whether the match at `start..end` sits in text (see [`scan_bytes`]).
    fn in_text(&self, kind: Kind, start: usize, end: usize) -> bool {
        if self.whole {
            return true;
        }
        if !*self
            .texty
            .get_or_init(|| is_text(self.text.chars(), MIN_STRING_RUN))
        {
            return false;
        }
        let before = &self.text[..start];
        let left = edge_in_text(before.chars().rev(), self.left);
        match kind {
            Kind::Prefix => left,
            Kind::Exact | Kind::Substring => {
                left && edge_in_text(self.text[end..].chars(), self.right)
            }
        }
    }
}

/// Whether one edge of a match is in text, given the characters `outward`
/// from it and whether the run's end on that side is a string end (`None`:
/// a window cut, which [`EDGE`] keeps out of reach).
fn edge_in_text(mut outward: impl Iterator<Item = char> + Clone, end: Option<bool>) -> bool {
    match outward.clone().next() {
        None => end == Some(true),
        Some(ch) if matches!(ch, ' ' | '\t' | '\n' | '\r') || ch.is_ascii_punctuation() => {
            let reached = outward.clone().nth(CONTEXT - 1).is_none();
            is_text(outward.by_ref().take(CONTEXT), 1) || (reached && end == Some(true))
        }
        Some(_) => false,
    }
}

/// Whether `chars` has at least `min` characters and at least half of them
/// are lowercase letters or spaces.
fn is_text(chars: impl Iterator<Item = char>, min: usize) -> bool {
    let (mut all, mut texty) = (0, 0);
    for ch in chars {
        all += 1;
        texty += usize::from(ch == ' ' || ch.is_lowercase());
    }
    all >= min && 2 * texty >= all
}

fn is_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Whether `run` contains `<sep>(Users|home)<sep><utf8-user><sep><dotdir>`
/// (supporting Windows case variants on `Users` and `<dotdir>`, mixed `/` and
/// `\`, and UTF-8 usernames), with `<dotdir>` bounded by `/`, `\`, a line
/// break, or the end of `run` when `end_bounds` (the run's real end, not a
/// window cut).
fn has_embedded_toolchain_path(run: &str, dotdir: &str, end_bounds: bool) -> bool {
    let bytes = run.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if !is_sep(b) {
            continue;
        }
        let after_first_sep = &run[idx + 1..];
        let after_root = if after_first_sep.len() >= 6
            && after_first_sep.is_char_boundary(5)
            && after_first_sep[..5].eq_ignore_ascii_case("users")
            && is_sep(after_first_sep.as_bytes()[5])
        {
            &after_first_sep[6..]
        } else if b == b'/' && after_first_sep.len() >= 5 && after_first_sep.starts_with("home/") {
            &after_first_sep[5..]
        } else {
            continue;
        };
        let user_len: usize = after_root
            .chars()
            .take_while(|&c| !matches!(c, '/' | '\\' | '"') && !c.is_control())
            .map(char::len_utf8)
            .sum();
        if user_len == 0 || after_root[..user_len].trim().is_empty() {
            continue;
        }
        let after_user = &after_root[user_len..];
        let Some(&next_sep) = after_user.as_bytes().first() else {
            continue;
        };
        if !is_sep(next_sep) {
            continue;
        }
        let after_user_sep = &after_user[1..];
        if after_user_sep.len() >= dotdir.len()
            && after_user_sep.is_char_boundary(dotdir.len())
            && after_user_sep[..dotdir.len()].eq_ignore_ascii_case(dotdir)
        {
            let tail = &after_user_sep[dotdir.len()..];
            if (end_bounds && tail.is_empty()) || tail.starts_with(['/', '\\', '\n', '\r']) {
                return true;
            }
        }
    }
    false
}
