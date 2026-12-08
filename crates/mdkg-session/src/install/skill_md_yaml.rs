//! Standard-YAML frontmatter reader shared by `skills` validation/reads and
//! `skill_md::declared_scripts`.
//!
//! Keeps mdkg's skill metadata aligned with standard YAML parsers (PyYAML,
//! libyaml/Psych, serde_yaml):
//! - Rejects indented top-level mapping keys, missing whitespace after `:`,
//!   unquoted `: ` / trailing `:` in plain scalars, leading YAML indicators,
//!   and lone or unclosed quotes.
//! - Accepts valid YAML constructs used in skills: quoted strings with commas
//!   or escapes inside flow lists (`["one,,two"]`, `["scripts/it\"s.sh"]`),
//!   folded/literal block scalars (`>-`, `|`), block sequences, and flow
//!   mappings on extension keys (`x-example.options: {limit: 3}`).

use mdkg_format::Code;
use mdkg_format::frontmatter::{
    Lexical, MAX_FRONTMATTER_LINE_BYTES, MAX_FRONTMATTER_LINES, MAX_FRONTMATTER_LIST_ITEMS,
    is_core_key, is_extension_key,
};

/// A decoded SKILL.md frontmatter value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillValue {
    String(String),
    Bool(bool),
    Null,
    Number(String),
    List(Vec<String>),
    /// Flow mapping (e.g. `x-example.options: {limit: 3}`), preserved for
    /// extension/unknown keys and rejected where a string or list is required.
    Mapping(String),
}

impl SkillValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SkillValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            SkillValue::List(items) => Some(items),
            _ => None,
        }
    }
}

/// A structural or syntax error in SKILL.md frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub code: Code,
    pub message: String,
}

/// Decoded SKILL.md frontmatter and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    entries: Vec<(String, SkillValue)>,
    pub body: String,
    /// Flow-list keys whose unquoted items contain `:` (1-based line, key).
    pub unquoted_list_colons: Vec<(usize, String)>,
}

impl ParsedSkill {
    pub fn get(&self, key: &str) -> Option<&SkillValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| k.as_str())
    }
}

/// Parses a SKILL.md's frontmatter (after `skill_md::canonical` key
/// translation) using strict standard YAML rules.
pub fn parse_frontmatter(content: &str) -> Result<ParsedSkill, ParseError> {
    parse_frontmatter_with(content, false)
}

/// Parses a SKILL.md's frontmatter for read-only callers (`skills show`,
/// `skills list`, `declared_scripts`) with a narrow compatibility fallback
/// allowing legacy plain scalars containing `: ` (such as the `0.7.4`–`0.7.7`
/// shipped `mdkg-workflow` description) while keeping all other YAML checks
/// strict. `skills validate` always uses strict [`parse_frontmatter`].
pub fn parse_frontmatter_lenient(content: &str) -> Result<ParsedSkill, ParseError> {
    parse_frontmatter_with(content, true)
}

fn parse_frontmatter_with(
    content: &str,
    allow_legacy_plain_colon: bool,
) -> Result<ParsedSkill, ParseError> {
    let mut header_lines: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut line_index = 0usize;
    let mut body_start = None;
    loop {
        let newline = content[start..].find('\n').map(|i| start + i);
        let raw_end = newline.unwrap_or(content.len());
        let mut line = &content[start..raw_end];
        if newline.is_some() {
            line = line.strip_suffix('\r').unwrap_or(line);
        }
        if line_index == 0 {
            if Lexical::Js.trim(line) != "---" {
                return Err(ParseError {
                    line: 1,
                    code: Code::FrontmatterMissingOpen,
                    message: "frontmatter must start with ---".into(),
                });
            }
        } else if !line.starts_with([' ', '\t']) && Lexical::Js.trim(line) == "---" {
            if line_index > MAX_FRONTMATTER_LINES {
                return Err(ParseError {
                    line: 1,
                    code: Code::FrontmatterTooLarge,
                    message: format!("frontmatter exceeds {MAX_FRONTMATTER_LINES} lines"),
                });
            }
            body_start = Some(newline.map_or(content.len(), |n| n + 1));
            break;
        } else if line_index <= MAX_FRONTMATTER_LINES {
            header_lines.push(line);
        }
        match newline {
            Some(n) => {
                start = n + 1;
                line_index += 1;
            }
            None => break,
        }
    }
    let Some(body_start) = body_start else {
        return Err(ParseError {
            line: 1,
            code: Code::FrontmatterUnclosed,
            message: "frontmatter closing --- not found".into(),
        });
    };

    for (idx, line) in header_lines.iter().enumerate() {
        if line.len() > MAX_FRONTMATTER_LINE_BYTES {
            return Err(ParseError {
                line: idx + 2,
                code: Code::FrontmatterTooLarge,
                message: format!("frontmatter line exceeds {MAX_FRONTMATTER_LINE_BYTES} bytes"),
            });
        }
    }

    let mut entries: Vec<(String, SkillValue)> = Vec::new();
    let mut unquoted_list_colons = Vec::new();
    let mut i = 0usize;
    while i < header_lines.len() {
        let line = header_lines[i];
        let line_no = i + 2;
        let trimmed = line.trim_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err(ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!(
                    "line {line_no}: unexpected indentation before top-level mapping key"
                ),
            });
        }
        let Some(colon) = line.find(':') else {
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterNotKeyValue,
                message: "frontmatter lines must be key: value".into(),
            });
        };
        let key = line[..colon].trim_end_matches([' ', '\t']);
        let after = &line[colon + 1..];
        if !is_core_key(key) && !is_extension_key(key) {
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterInvalidKey,
                message: format!("invalid key: {key}"),
            });
        }
        if entries.iter().any(|(k, _)| k == key) {
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterDuplicateKey,
                message: format!("duplicate key: {key}"),
            });
        }
        if !after.is_empty() && !after.starts_with([' ', '\t']) {
            return Err(ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!("line {line_no} ({key}): YAML requires whitespace after ':'"),
            });
        }
        let val = after.trim_matches([' ', '\t']);
        if let Some(block) = parse_block_header(val).map_err(|msg| ParseError {
            line: line_no,
            code: Code::SkillInvalid,
            message: format!("line {line_no} ({key}): {msg}"),
        })? {
            i += 1;
            let text = consume_block_scalar(&header_lines, &mut i, block, line_no, key)?;
            entries.push((key.to_string(), SkillValue::String(text)));
            continue;
        }
        let without_comment = strip_line_comment(val);
        if without_comment.is_empty() {
            i += 1;
            if let Some(items) = consume_block_sequence(&header_lines, &mut i, key)? {
                entries.push((key.to_string(), SkillValue::List(items)));
                continue;
            }
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterEmptyValue,
                message: "value must not be empty".into(),
            });
        }
        if val.starts_with('[') {
            let (items, has_unquoted_colon) = parse_flow_list(val).map_err(|msg| ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!("line {line_no} ({key}): {msg}"),
            })?;
            if has_unquoted_colon {
                unquoted_list_colons.push((line_no, key.to_string()));
            }
            entries.push((key.to_string(), SkillValue::List(items)));
            i += 1;
            continue;
        }
        if val.starts_with('{') {
            validate_flow_mapping(val).map_err(|msg| ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!("line {line_no} ({key}): {msg}"),
            })?;
            entries.push((key.to_string(), SkillValue::Mapping(val.to_string())));
            i += 1;
            continue;
        }
        let value = if val.starts_with(['"', '\'']) {
            let decoded = decode_scalar(val).map_err(|msg| ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!("line {line_no} ({key}): {msg}"),
            })?;
            SkillValue::String(decoded)
        } else {
            let decoded =
                decode_scalar_with(val, allow_legacy_plain_colon).map_err(|msg| ParseError {
                    line: line_no,
                    code: Code::SkillInvalid,
                    message: format!("line {line_no} ({key}): {msg}"),
                })?;
            classify_plain_scalar(&decoded)
        };
        entries.push((key.to_string(), value));
        i += 1;
    }

    let body = content[body_start..].replace("\r\n", "\n");
    Ok(ParsedSkill {
        entries,
        body,
        unquoted_list_colons,
    })
}

/// Classifies a decoded plain (unquoted) YAML 1.2 core-schema scalar so
/// unquoted `null`, `~`, booleans, integers and floats are not silently
/// accepted as string fields (`name`, `description`, `version`).
fn classify_plain_scalar(plain: &str) -> SkillValue {
    match plain {
        "null" | "Null" | "NULL" | "~" => SkillValue::Null,
        "true" | "True" | "TRUE" => SkillValue::Bool(true),
        "false" | "False" | "FALSE" => SkillValue::Bool(false),
        _ if is_yaml_number(plain) => SkillValue::Number(plain.to_string()),
        _ => SkillValue::String(plain.to_string()),
    }
}

/// Whether a plain YAML scalar matches YAML 1.2 core-schema integer or float
/// syntax (`42`, `-7`, `0x10`, `0o7`, `3.14`, `1e5`, `.inf`, `.nan`). Semver
/// strings like `0.7.8` have multiple dots and return `false`.
fn is_yaml_number(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if matches!(s, ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    if let Some(hex) = s.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(oct) = s.strip_prefix("0o") {
        return !oct.is_empty() && oct.bytes().all(|b| (b'0'..=b'7').contains(&b));
    }
    if !unsigned.is_empty() && unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // Float: optional mantissa with single dot and/or exponent.
    let (mantissa, exp) = match unsigned.find(['e', 'E']) {
        Some(idx) => (&unsigned[..idx], Some(&unsigned[idx + 1..])),
        None => (unsigned, None),
    };
    if let Some(e) = exp {
        let e_digits = e.strip_prefix(['+', '-']).unwrap_or(e);
        if e_digits.is_empty() || !e_digits.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    } else if !mantissa.contains('.') {
        return false;
    }
    let mut parts = mantissa.split('.');
    let Some(int_part) = parts.next() else {
        return false;
    };
    let frac_part = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let int_ok = int_part.bytes().all(|b| b.is_ascii_digit());
    let frac_ok = frac_part.is_none_or(|f| f.bytes().all(|b| b.is_ascii_digit()));
    let has_digit = !int_part.is_empty() || frac_part.is_some_and(|f| !f.is_empty());
    int_ok && frac_ok && has_digit
}

/// If `val` is a valid YAML block scalar header (`|`, `>-`, `|2`, etc.),
/// returns `Some(explicit_indent)`.
pub(super) fn block_scalar_indent(val: &str) -> Option<Option<usize>> {
    parse_block_header(val).ok().flatten().map(|h| h.indent)
}

pub(super) fn is_block_scalar_header(val: &str) -> bool {
    block_scalar_indent(val).is_some()
}

#[derive(Clone, Copy)]
enum BlockStyle {
    Literal,
    Folded,
}

#[derive(Clone, Copy)]
enum Chomp {
    Clip,
    Strip,
    Keep,
}

#[derive(Clone, Copy)]
struct BlockHeader {
    style: BlockStyle,
    chomp: Chomp,
    indent: Option<usize>,
}

fn parse_block_header(val: &str) -> Result<Option<BlockHeader>, String> {
    let Some(first) = val.chars().next() else {
        return Ok(None);
    };
    let style = match first {
        '|' => BlockStyle::Literal,
        '>' => BlockStyle::Folded,
        _ => return Ok(None),
    };
    let mut rest = &val[1..];
    let mut chomp = Chomp::Clip;
    let mut indent = None;
    let mut seen_chomp = false;
    while let Some(c) = rest.chars().next() {
        match c {
            '-' if !seen_chomp => {
                chomp = Chomp::Strip;
                seen_chomp = true;
                rest = &rest[1..];
            }
            '+' if !seen_chomp => {
                chomp = Chomp::Keep;
                seen_chomp = true;
                rest = &rest[1..];
            }
            '1'..='9' if indent.is_none() => {
                indent = Some((c as u8 - b'0') as usize);
                rest = &rest[1..];
            }
            ' ' | '\t' => break,
            _ => {
                return Err(format!(
                    "invalid YAML block scalar header `{val}`; quote the value if it is a plain string"
                ));
            }
        }
    }
    let trailing = rest.trim_start_matches([' ', '\t']);
    if !trailing.is_empty() && !trailing.starts_with('#') {
        return Err(format!(
            "unexpected text `{trailing}` in YAML block scalar header"
        ));
    }
    Ok(Some(BlockHeader {
        style,
        chomp,
        indent,
    }))
}

fn consume_block_scalar(
    lines: &[&str],
    i: &mut usize,
    header: BlockHeader,
    header_line: usize,
    key: &str,
) -> Result<String, ParseError> {
    let mut raw: Vec<&str> = Vec::new();
    let mut indent = header.indent;
    let mut max_blank_spaces = 0usize;
    while *i < lines.len() {
        let line = lines[*i];
        if line.trim_matches([' ', '\t']).is_empty() {
            let spaces = line.bytes().take_while(|&b| b == b' ').count();
            if indent.is_none() {
                max_blank_spaces = max_blank_spaces.max(spaces);
            }
            raw.push(line);
            *i += 1;
            continue;
        }
        if line.starts_with('\t') {
            return Err(ParseError {
                line: *i + 2,
                code: Code::SkillInvalid,
                message: format!(
                    "line {} ({key}): tabs cannot indent a YAML block scalar",
                    *i + 2
                ),
            });
        }
        if !line.starts_with(' ') {
            break;
        }
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        match indent {
            Some(ind) if spaces < ind => {
                // In YAML 1.2, a less-indented `# comment` line ends the block
                // scalar and belongs to the surrounding document as a comment.
                if line[spaces..].starts_with('#') {
                    break;
                }
                return Err(ParseError {
                    line: *i + 2,
                    code: Code::SkillInvalid,
                    message: format!(
                        "line {} ({key}): block scalar line is indented less than {ind} spaces",
                        *i + 2
                    ),
                });
            }
            None => {
                if spaces < max_blank_spaces {
                    return Err(ParseError {
                        line: *i + 2,
                        code: Code::SkillInvalid,
                        message: format!(
                            "line {} ({key}): leading blank line is indented more than block scalar content",
                            *i + 2
                        ),
                    });
                }
                indent = Some(spaces);
            }
            _ => {}
        }
        raw.push(line);
        *i += 1;
    }
    let Some(indent) = indent else {
        return Ok(String::new());
    };
    let mut stripped: Vec<String> = Vec::with_capacity(raw.len());
    for (offset, line) in raw.iter().enumerate() {
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if line.trim_matches([' ', '\t']).is_empty() {
            stripped.push(if spaces > indent {
                line[indent..].to_string()
            } else {
                String::new()
            });
        } else if spaces < indent {
            return Err(ParseError {
                line: header_line + 1 + offset,
                code: Code::SkillInvalid,
                message: format!(
                    "line {} ({key}): block scalar line is indented less than {indent} spaces",
                    header_line + 1 + offset
                ),
            });
        } else {
            stripped.push(line[indent..].to_string());
        }
    }
    let last_non_empty = stripped.iter().rposition(|l| !l.is_empty());
    let Some(last_idx) = last_non_empty else {
        return Ok(match header.chomp {
            Chomp::Keep => "\n".repeat(stripped.len()),
            Chomp::Clip | Chomp::Strip => String::new(),
        });
    };
    let content = &stripped[..=last_idx];
    let trailing_blanks = stripped.len() - 1 - last_idx;
    let mut out = match header.style {
        BlockStyle::Literal => content.join("\n"),
        BlockStyle::Folded => {
            let mut folded = String::new();
            let mut prev_more_indented = false;
            let mut blank_run = 0usize;
            for (idx, line) in content.iter().enumerate() {
                if line.is_empty() {
                    blank_run += 1;
                    continue;
                }
                let more_indented = line.starts_with([' ', '\t']);
                if idx > 0 && !folded.is_empty() {
                    if blank_run > 0 {
                        for _ in 0..blank_run {
                            folded.push('\n');
                        }
                        if prev_more_indented || more_indented {
                            folded.push('\n');
                        }
                    } else if prev_more_indented || more_indented {
                        folded.push('\n');
                    } else {
                        folded.push(' ');
                    }
                } else if blank_run > 0 {
                    for _ in 0..blank_run {
                        folded.push('\n');
                    }
                }
                folded.push_str(line);
                prev_more_indented = more_indented;
                blank_run = 0;
            }
            folded
        }
    };
    match header.chomp {
        Chomp::Strip => {}
        Chomp::Clip => out.push('\n'),
        Chomp::Keep => {
            out.push('\n');
            for _ in 0..trailing_blanks {
                out.push('\n');
            }
        }
    }
    Ok(out)
}

pub(super) fn block_seq_item(line: &str) -> Option<(usize, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[indent..];
    let after = rest.strip_prefix('-')?;
    if after.is_empty() {
        Some((indent, ""))
    } else if after.starts_with([' ', '\t']) {
        Some((indent, after.trim_matches([' ', '\t'])))
    } else {
        None
    }
}

fn consume_block_sequence(
    lines: &[&str],
    i: &mut usize,
    key: &str,
) -> Result<Option<Vec<String>>, ParseError> {
    let mut probe = *i;
    while probe < lines.len() {
        let t = lines[probe].trim_matches([' ', '\t']);
        if t.is_empty() || t.starts_with('#') {
            probe += 1;
        } else {
            break;
        }
    }
    let Some((seq_indent, _)) = lines.get(probe).and_then(|l| block_seq_item(l)) else {
        return Ok(None);
    };
    let mut items = Vec::new();
    *i = probe;
    while *i < lines.len() {
        let line = lines[*i];
        let line_no = *i + 2;
        let t = line.trim_matches([' ', '\t']);
        if t.is_empty() || t.starts_with('#') {
            *i += 1;
            continue;
        }
        let Some((indent, raw_item)) = block_seq_item(line) else {
            break;
        };
        if indent != seq_indent {
            return Err(ParseError {
                line: line_no,
                code: Code::SkillInvalid,
                message: format!("line {line_no} ({key}): inconsistent YAML sequence indentation"),
            });
        }
        if raw_item.is_empty() {
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterEmptyListItem,
                message: "list items must be non-empty".into(),
            });
        }
        let decoded = decode_scalar(raw_item).map_err(|msg| ParseError {
            line: line_no,
            code: Code::SkillInvalid,
            message: format!("line {line_no} ({key}): {msg}"),
        })?;
        items.push(decoded);
        if items.len() > MAX_FRONTMATTER_LIST_ITEMS {
            return Err(ParseError {
                line: line_no,
                code: Code::FrontmatterTooLarge,
                message: format!("list exceeds {MAX_FRONTMATTER_LIST_ITEMS} items"),
            });
        }
        *i += 1;
    }
    Ok(Some(items))
}

pub(super) fn strip_line_comment(raw: &str) -> &str {
    let end = raw
        .char_indices()
        .find(|&(i, c)| c == '#' && (i == 0 || raw[..i].ends_with([' ', '\t'])))
        .map_or(raw.len(), |(i, _)| i);
    raw[..end].trim_end_matches([' ', '\t'])
}

/// Checks whether a plain (unquoted) YAML scalar violates standard YAML rules.
fn check_plain_scalar(plain: &str, in_flow: bool) -> Result<(), String> {
    check_plain_scalar_with(plain, in_flow, false)
}

fn check_plain_scalar_with(
    plain: &str,
    in_flow: bool,
    allow_legacy_plain_colon: bool,
) -> Result<(), String> {
    let Some(first) = plain.chars().next() else {
        return Ok(());
    };
    if matches!(
        first,
        ',' | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return Err(format!(
            "plain YAML scalar cannot start with `{first}`; quote the value"
        ));
    }
    if matches!(first, '-' | '?' | ':') {
        let next = plain[first.len_utf8()..].chars().next();
        let blocked = next.is_none_or(|c| {
            matches!(c, ' ' | '\t') || (in_flow && matches!(c, ',' | '[' | ']' | '{' | '}'))
        });
        if blocked {
            return Err(format!(
                "plain YAML scalar cannot start with `{first}` here; quote the value"
            ));
        }
    }
    if !allow_legacy_plain_colon
        && (plain.ends_with(':') || plain.contains(": ") || plain.contains(":\t"))
    {
        return Err("unquoted `: ` or trailing `:` is invalid in YAML; quote the value".into());
    }
    Ok(())
}

/// Consumes a quoted scalar starting at `raw[0]` (`"` or `'`), validating its
/// YAML escapes via [`decode_scalar`] and returning `(decoded, bytes_consumed)`.
fn take_quoted_scalar(raw: &str) -> Result<(String, usize), String> {
    let Some(first @ ('"' | '\'')) = raw.chars().next() else {
        return Err("expected quoted YAML scalar".into());
    };
    let mut end = None;
    let mut chars = raw[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        if first == '\'' {
            if c == '\'' {
                if raw[1 + i + 1..].starts_with('\'') {
                    chars.next();
                } else {
                    end = Some(1 + i + 1);
                    break;
                }
            }
        } else if c == '\\' {
            if chars.next().is_none() {
                break;
            }
        } else if c == '"' {
            end = Some(1 + i + 1);
            break;
        }
    }
    let Some(close) = end else {
        return Err(format!(
            "a value opened with {first} has no closing {first}"
        ));
    };
    let decoded = decode_scalar(&raw[..close])?;
    Ok((decoded, close))
}

/// Validates a single-line YAML flow mapping (`{...}`), recursively checking
/// entry grammar (rejecting empty entries like `{limit: 3,,}`), nested flow
/// collections, and quoted string escapes (`{label: "bad\q"}`).
fn validate_flow_mapping(raw: &str) -> Result<(), String> {
    let rest = parse_flow_mapping_prefix(raw, 0)?;
    let t = rest.trim_start_matches([' ', '\t']);
    if t.is_empty() || (t.starts_with('#') && t.len() < rest.len()) {
        Ok(())
    } else {
        Err("unexpected text after closing `}` in YAML flow mapping".into())
    }
}

const MAX_FLOW_DEPTH: usize = 32;

fn parse_flow_mapping_prefix(raw: &str, depth: usize) -> Result<&str, String> {
    if depth > MAX_FLOW_DEPTH {
        return Err("YAML flow mapping nesting too deep".into());
    }
    let Some(mut rest) = raw.strip_prefix('{') else {
        return Err("flow mapping must start with `{`".into());
    };
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = rest.strip_prefix('}') {
            return Ok(after);
        }
        if rest.is_empty() {
            return Err("unclosed YAML flow mapping".into());
        }
        if rest.starts_with(',') {
            return Err("empty entry in YAML flow mapping".into());
        }
        // Parse mapping key (quoted or plain up to `:` / flow separator).
        let (key_is_quoted, after_key) = if rest.starts_with(['"', '\'']) {
            let (_, used) = take_quoted_scalar(rest)?;
            (true, &rest[used..])
        } else {
            let mut key_end = None;
            let bytes = rest.as_bytes();
            for (i, c) in rest.char_indices() {
                if c == ':' {
                    let next = bytes.get(i + 1).copied();
                    if next.is_none_or(|b| matches!(b, b' ' | b'\t' | b',' | b'}' | b']')) {
                        key_end = Some(i);
                        break;
                    }
                } else if matches!(c, ',' | '}' | '{' | '[' | ']') {
                    key_end = Some(i);
                    break;
                }
            }
            let end = key_end.unwrap_or(rest.len());
            let key_plain = rest[..end].trim_end_matches([' ', '\t']);
            if key_plain.is_empty() {
                return Err("empty key in YAML flow mapping".into());
            }
            check_plain_scalar(key_plain, true)?;
            (false, &rest[end..])
        };
        rest = after_key.trim_start_matches([' ', '\t']);
        // YAML flow mappings allow implicit null value (`{a, b: 1}`), or `: <val>`.
        if let Some(after_colon) = rest.strip_prefix(':') {
            // Unquoted keys require whitespace or flow terminator after `:`.
            if !key_is_quoted
                && !after_colon.is_empty()
                && !after_colon.starts_with([' ', '\t', ',', '}'])
            {
                return Err("YAML flow mapping requires whitespace after `:`".into());
            }
            rest = after_colon.trim_start_matches([' ', '\t']);
            // Empty value before `,` or `}` is implicit null in YAML.
            if !rest.starts_with([',', '}']) {
                rest = parse_flow_value_prefix(rest, depth + 1)?;
                rest = rest.trim_start_matches([' ', '\t']);
            }
        }
        if let Some(after) = rest.strip_prefix(',') {
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix('}') {
            return Ok(after);
        }
        return Err("expected `,` or `}` in YAML flow mapping".into());
    }
}

fn parse_flow_value_prefix(raw: &str, depth: usize) -> Result<&str, String> {
    if depth > MAX_FLOW_DEPTH {
        return Err("YAML flow nesting too deep".into());
    }
    if raw.starts_with('{') {
        return parse_flow_mapping_prefix(raw, depth);
    }
    if raw.starts_with('[') {
        return parse_flow_seq_prefix(raw, depth);
    }
    if raw.starts_with(['"', '\'']) {
        let (_, used) = take_quoted_scalar(raw)?;
        return Ok(&raw[used..]);
    }
    let mut end = raw.len();
    for (i, c) in raw.char_indices() {
        if matches!(c, ',' | '}' | ']') {
            end = i;
            break;
        }
        if matches!(c, '{' | '[') {
            return Err(format!(
                "flow indicator `{c}` is not allowed in an unquoted YAML flow value; quote the value"
            ));
        }
    }
    let plain = raw[..end].trim_end_matches([' ', '\t']);
    if plain.is_empty() {
        return Err("empty value in YAML flow collection".into());
    }
    if plain.starts_with('#') || plain.contains(" #") || plain.contains("\t#") {
        return Err("unquoted `#` comment inside YAML flow collection; quote the value".into());
    }
    check_plain_scalar(plain, true)?;
    Ok(&raw[end..])
}

fn parse_flow_seq_prefix(raw: &str, depth: usize) -> Result<&str, String> {
    if depth > MAX_FLOW_DEPTH {
        return Err("YAML flow nesting too deep".into());
    }
    let Some(mut rest) = raw.strip_prefix('[') else {
        return Err("flow sequence must start with `[`".into());
    };
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = rest.strip_prefix(']') {
            return Ok(after);
        }
        if rest.is_empty() {
            return Err("unclosed YAML flow sequence".into());
        }
        if rest.starts_with(',') {
            return Err("empty item in YAML flow sequence".into());
        }
        rest = parse_flow_value_prefix(rest, depth + 1)?;
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = rest.strip_prefix(',') {
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix(']') {
            return Ok(after);
        }
        return Err("expected `,` or `]` in YAML flow sequence".into());
    }
}

/// Parses a single-line YAML flow sequence (`[...]`), decoding quoted items
/// and checking plain items against standard YAML rules. Supports YAML trailing
/// commas (`[scripts/tool.sh,]`), apostrophes in plain items (`[don't, skip]`),
/// and enforces [`MAX_FRONTMATTER_LIST_ITEMS`] on both quoted and plain items.
/// Returns the decoded items and whether any unquoted item contains `:` (which
/// fails older/strict YAML parsers such as macOS Ruby Psych).
pub fn parse_flow_list(raw: &str) -> Result<(Vec<String>, bool), String> {
    let Some(mut rest) = raw.strip_prefix('[') else {
        return Err("list must be enclosed in [ ]".into());
    };
    let mut items = Vec::new();
    let mut has_unquoted_colon = false;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(trailing) = rest.strip_prefix(']') {
            let t = trailing.trim_start_matches([' ', '\t']);
            if !(t.is_empty() || t.starts_with('#') && t.len() < trailing.len()) {
                return Err("unexpected text after closing `]` in YAML flow list".into());
            }
            break;
        }
        let Some(first) = rest.chars().next() else {
            return Err("list must be enclosed in [ ]".into());
        };
        if first == ',' {
            return Err("empty item in YAML flow list".into());
        }
        if items.len() >= MAX_FRONTMATTER_LIST_ITEMS {
            return Err(format!("list exceeds {MAX_FRONTMATTER_LIST_ITEMS} items"));
        }
        if matches!(first, '"' | '\'') {
            let (decoded, used) = take_quoted_scalar(rest).map_err(|e| {
                if e.contains("no closing") {
                    format!("a list item opened with {first} has no closing {first}")
                } else {
                    e
                }
            })?;
            items.push(decoded);
            rest = rest[used..].trim_start_matches([' ', '\t']);
            if let Some(after) = rest.strip_prefix(',') {
                rest = after;
                continue;
            }
            if rest.starts_with(']') {
                continue;
            }
            return Err("unexpected text after quoted item in YAML flow list".into());
        }
        let mut stop = None;
        for (i, c) in rest.char_indices() {
            if c == ',' || c == ']' {
                stop = Some((i, c));
                break;
            }
            if matches!(c, '[' | '{' | '}') {
                return Err(format!(
                    "flow indicator `{c}` is not allowed in an unquoted YAML list item; quote the item"
                ));
            }
        }
        let Some((idx, delim)) = stop else {
            return Err("list must be enclosed in [ ]".into());
        };
        let plain = rest[..idx].trim_end_matches([' ', '\t']);
        if plain.is_empty() {
            return Err("empty item in YAML flow list".into());
        }
        if plain.starts_with('#') || plain.contains(" #") || plain.contains("\t#") {
            return Err("unquoted `#` comment inside YAML flow list; quote the item".into());
        }
        check_plain_scalar(plain, true)?;
        if plain.contains(':') {
            has_unquoted_colon = true;
        }
        items.push(plain.to_string());
        if delim == ',' {
            rest = &rest[idx + 1..];
        } else {
            rest = &rest[idx..];
        }
    }
    Ok((items, has_unquoted_colon))
}

/// A frontmatter scalar as YAML reads it: double quotes decode YAML escapes,
/// single quotes decode `''` as `'`, a comment (` #` and after) ends the
/// value, and plain scalars reject unquoted `: `, trailing `:`, and leading
/// YAML indicators so mdkg agrees with standard YAML parsers.
pub fn decode_scalar(raw: &str) -> Result<String, String> {
    decode_scalar_with(raw, false)
}

fn decode_scalar_with(raw: &str, allow_legacy_plain_colon: bool) -> Result<String, String> {
    let trailing = |rest: &str| -> Result<(), String> {
        let t = rest.trim_start_matches([' ', '\t']);
        if t.is_empty() || (t.starts_with('#') && t.len() < rest.len()) {
            Ok(())
        } else {
            Err("a quoted value has text after its closing quote".into())
        }
    };
    let quote = match raw.chars().next() {
        Some(q @ ('"' | '\'')) => q,
        _ => {
            let plain = strip_line_comment(raw);
            check_plain_scalar_with(plain, false, allow_legacy_plain_colon)?;
            return Ok(plain.to_string());
        }
    };
    let mut out = String::new();
    let mut chars = raw[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        if quote == '\'' {
            if c != '\'' {
                out.push(c);
            } else if raw[1 + i + 1..].starts_with('\'') {
                out.push('\'');
                chars.next();
            } else {
                trailing(&raw[1 + i + 1..])?;
                return Ok(out);
            }
            continue;
        }
        match c {
            '"' => {
                trailing(&raw[1 + i + 1..])?;
                return Ok(out);
            }
            '\\' => {
                let (_, e) = chars.next().ok_or("a value ends in a lone \\")?;
                let hex = |n: usize, chars: &mut std::str::CharIndices| -> Result<char, String> {
                    let digits: String = chars.by_ref().take(n).map(|(_, d)| d).collect();
                    u32::from_str_radix(&digits, 16)
                        .ok()
                        .filter(|_| digits.len() == n)
                        .and_then(char::from_u32)
                        .ok_or_else(|| format!("\\{e}{digits} isn't a character"))
                };
                out.push(match e {
                    '0' => '\0',
                    'a' => '\u{7}',
                    'b' => '\u{8}',
                    't' | '\t' => '\t',
                    'n' => '\n',
                    'v' => '\u{b}',
                    'f' => '\u{c}',
                    'r' => '\r',
                    'e' => '\u{1b}',
                    ' ' => ' ',
                    '"' => '"',
                    '/' => '/',
                    '\\' => '\\',
                    'N' => '\u{85}',
                    '_' => '\u{a0}',
                    'L' => '\u{2028}',
                    'P' => '\u{2029}',
                    'x' => hex(2, &mut chars)?,
                    'u' => hex(4, &mut chars)?,
                    'U' => hex(8, &mut chars)?,
                    other => return Err(format!("\\{other} isn't a YAML escape")),
                });
            }
            c => out.push(c),
        }
    }
    Err(format!(
        "a value opened with {quote} has no closing {quote}"
    ))
}
