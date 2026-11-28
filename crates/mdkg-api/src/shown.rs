//! How the kernel shows text it didn't write (a path, a field name) in a
//! diagnostic: control, format and bidirectional characters escaped.

/// Whether a scope holds a character that can't be shown as itself: a
/// control, format or bidirectional character, which would let a path
/// rewrite the text around it wherever it's shown to another actor.
pub fn hidden_characters(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(c,
                '\u{00AD}' | '\u{061C}' | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E007F}')
    })
}

/// A repository path for a terminal: control, format and bidirectional
/// characters escaped, other text (accented, CJK names) kept readable.
pub fn shown_path(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut buf = [0u8; 4];
            if hidden_characters(c.encode_utf8(&mut buf)) {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Text another actor may have chosen (a path, a name), safe for a
/// terminal: every control character and everything outside ASCII
/// escaped, so no format, bidirectional or invisible character slips
/// through a hand-kept list. Lease scopes and names are ASCII anyway.
pub fn shown(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c.to_string()
            } else {
                c.escape_unicode().to_string()
            }
        })
        .collect()
}
