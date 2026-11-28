//! Literal POSIX shell words for the commands mdkg generates and the
//! repair commands its hints print: the one quoting implementation
//! (KERNELFIRST P2HELPERS). A caller picks the policy, never its own
//! quoting.

/// Punctuation a guidance word may hold and still be printed bare.
pub const PLAIN_PUNCTUATION: &str = "/._-+:@%";

/// Punctuation a hint's ref, remote or pattern may hold bare (`init`,
/// `agents`, `doctor`): [`PLAIN_PUNCTUATION`] plus `=` and `,`.
pub const HINT_PUNCTUATION: &str = "_./:@%+=,-";

/// How an apostrophe is written between single-quoted segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apostrophe {
    /// `'\''`: closed, escaped and reopened.
    Backslash,
    /// `'"'"'`: closed, double-quoted and reopened, with no bare
    /// backslash, so a generated command an installer must recognize
    /// again reads the same to it.
    DoubleQuoted,
}

/// `word` single-quoted for POSIX sh, always.
pub fn quote_posix(word: &str) -> String {
    posix_word(word, None, Apostrophe::Backslash)
}

/// `word` as one POSIX sh word: bare when it is non-empty and every
/// character is ASCII alphanumeric or in `plain`, else single-quoted with
/// each apostrophe spelt as `apostrophe` says.
pub fn posix_word(word: &str, plain: Option<&str>, apostrophe: Apostrophe) -> String {
    let bare = plain.is_some_and(|p| {
        !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || p.contains(c))
    });
    if bare {
        return word.into();
    }
    let escaped = match apostrophe {
        Apostrophe::Backslash => r"'\''",
        Apostrophe::DoubleQuoted => r#"'"'"'"#,
    };
    format!("'{}'", word.replace('\'', escaped))
}

/// A guidance word: bare when plain ([`PLAIN_PUNCTUATION`]), else
/// single-quoted.
pub fn plain_word(word: &str) -> String {
    posix_word(word, Some(PLAIN_PUNCTUATION), Apostrophe::Backslash)
}

/// A hint's ref, remote, pattern or path: bare when plain
/// ([`HINT_PUNCTUATION`]), else single-quoted with `'"'"'`, so a value
/// pasted from the hint runs nothing.
pub fn hint_word(value: &str) -> String {
    posix_word(value, Some(HINT_PUNCTUATION), Apostrophe::DoubleQuoted)
}

/// `command` as one word in a shell line the user pastes: [`plain_word`],
/// except that a word holding a control character (a path's newline) is
/// quoted as bash and zsh read `$'...'`, so the guidance stays on its
/// lines and still names the real path (e2e B8, orchestrator #16197).
pub fn shell_word(command: &str) -> String {
    if !command.chars().any(char::is_control) {
        return plain_word(command);
    }
    let mut out = String::from("$'");
    for c in command.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("\\x{b:02x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guidance_word_is_bare_only_when_a_shell_reads_nothing_in_it() {
        assert_eq!(shell_word("mdkg"), "mdkg");
        assert_eq!(
            shell_word("/usr/local/bin/mdkg-next"),
            "/usr/local/bin/mdkg-next"
        );
        assert_eq!(shell_word("/opt/my tools/mdkg"), "'/opt/my tools/mdkg'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(""), "''");
        // A control character: bash and zsh's ANSI-C quoting.
        assert_eq!(shell_word("a\nb"), r"$'a\nb'");
        assert_eq!(shell_word("it's\t\\\u{1}"), r"$'it\'s\t\\\x01'");
        assert_eq!(plain_word("a\nb"), "'a\nb'");
    }

    #[test]
    fn a_quoted_word_is_always_quoted() {
        assert_eq!(quote_posix("refs/heads/main"), "'refs/heads/main'");
        assert_eq!(
            quote_posix("refs/heads/a$(x)'b"),
            r"'refs/heads/a$(x)'\''b'"
        );
        assert_eq!(quote_posix(""), "''");
    }

    #[test]
    fn a_hint_word_keeps_commas_and_equals_bare_and_double_quotes_apostrophes() {
        assert_eq!(
            hint_word("refs/heads/mdkg-graph:.mdkg/README.md"),
            "refs/heads/mdkg-graph:.mdkg/README.md"
        );
        assert_eq!(hint_word("a=b,c"), "a=b,c");
        assert_eq!(hint_word("refs/heads/$(id):x"), "'refs/heads/$(id):x'");
        assert_eq!(hint_word("it's"), r#"'it'"'"'s'"#);
        assert_eq!(hint_word("é"), "'é'");
        assert_eq!(plain_word("a=b"), "'a=b'");
    }

    #[test]
    fn a_policy_names_its_own_bare_punctuation_and_apostrophe() {
        assert_eq!(posix_word("a=b", Some("="), Apostrophe::Backslash), "a=b");
        assert_eq!(posix_word("a%b", Some("="), Apostrophe::Backslash), "'a%b'");
        assert_eq!(
            posix_word("it's", None, Apostrophe::DoubleQuoted),
            r#"'it'"'"'s'"#
        );
        assert_eq!(posix_word("", Some("/"), Apostrophe::Backslash), "''");
    }
}
