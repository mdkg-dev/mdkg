//! Codex's apply_patch format, the one hand-written reader of it: the paths
//! a patch writes, for the edit guard. Codex sends the patch as PreToolUse's
//! `tool_input.command`; OpenCode's own `apply_patch` tool takes the same
//! format. Written against codex-rs/apply-patch at rust-v0.164.0 and checked
//! against rust-v0.169.0's streaming parser and its corpus golden
//! (`tests/fixtures/hook-native/codex-0.169.0/`): Add, Delete, Update and
//! Move hunks, `*** End of File` before another `@@` chunk, and the lenient
//! heredoc wrapper. 0.169's leading `*** Environment ID:` line stays refused:
//! a remote environment's paths can't be checked against local leases.

use std::collections::HashSet;

/// How strictly [`read`] holds a patch to the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// The format, as Codex's own parser reads it.
    Strict,
    /// The format, except that an update hunk may have no change.
    EmptyUpdates,
    /// Only the file headers, as mdkg read OpenCode's patches before the
    /// native hook formats moved here: each raw line that starts with a hunk
    /// header or `*** Move to: ` names its path, trimmed; every other line,
    /// the markers among them, is skipped, and nothing is refused.
    HeadersOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hunk {
    None,
    Add,
    Delete,
    Update,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chunk {
    None,
    Empty,
    Lines,
    End,
}

/// The headers that start a hunk, and the hunk each starts.
const HEADERS: &[(&str, Hunk)] = &[
    ("*** Add File: ", Hunk::Add),
    ("*** Delete File: ", Hunk::Delete),
    ("*** Update File: ", Hunk::Update),
];

/// Extract the local write set without interpreting patch contents or reading
/// files. Header whitespace follows 0.164.0: trim both ends outside an update,
/// only the end inside one (a leading space there is a context-line marker).
/// Preserve the path after its fixed marker, including a leading space.
/// Unsupported or malformed syntax is an error, never an empty write set.
pub fn patch_paths(patch: &str) -> Result<Vec<String>, String> {
    read(patch, Reading::Strict)
}

/// [`patch_paths`], except that an update hunk with no change (a bare
/// `*** Move to:`, or nothing after its header) still names its paths:
/// OpenCode's strict caller.
pub fn patch_paths_allowing_empty_updates(patch: &str) -> Result<Vec<String>, String> {
    read(patch, Reading::EmptyUpdates)
}

/// The paths of OpenCode's patch as mdkg read them before the native hook
/// formats moved here: the file headers alone, each path trimmed, every other
/// line skipped. This is the `mdkg hooks` router's reading, and the port
/// keeps its output; an empty result is the caller's to refuse.
pub(super) fn patch_paths_as_before(patch: &str) -> Vec<String> {
    read(patch, Reading::HeadersOnly).unwrap_or_default()
}

fn read(patch: &str, reading: Reading) -> Result<Vec<String>, String> {
    let headers_only = reading == Reading::HeadersOnly;
    let empty_updates = reading != Reading::Strict;
    let mut lines: Vec<&str> = if headers_only {
        patch.lines().collect()
    } else {
        patch.trim().lines().collect()
    };
    if !headers_only {
        if lines.len() >= 4
            && matches!(lines[0], "<<EOF" | "<<'EOF'" | "<<\"EOF\"")
            && lines.last().is_some_and(|line| line.ends_with("EOF"))
        {
            lines = lines[1..lines.len() - 1].to_vec();
        }
        if lines.len() < 2
            || lines[0].trim() != "*** Begin Patch"
            || lines.last().map(|s| s.trim()) != Some("*** End Patch")
        {
            return Err("Codex apply_patch requires Begin Patch and End Patch markers".into());
        }
        lines = lines[1..lines.len() - 1].to_vec();
    }
    let invalid = || "Codex apply_patch has malformed or unsupported patch syntax".to_string();
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut path = |p: &str| -> Result<(), String> {
        let p = if headers_only { p.trim() } else { p };
        if headers_only && p.is_empty() {
            return Ok(());
        }
        if !headers_only && (p.is_empty() || p.chars().any(char::is_control)) {
            return Err("Codex apply_patch has an empty or control-containing path".into());
        }
        if seen.insert(p.to_string()) {
            paths.push(p.to_string());
        }
        Ok(())
    };
    let mut hunk = Hunk::None;
    let mut chunk = Chunk::None;
    let mut moved = false;
    for line in &lines {
        let header = if headers_only {
            line
        } else if hunk == Hunk::Update {
            line.trim_end()
        } else {
            line.trim()
        };
        // A remote environment's paths cannot be checked against local leases.
        if !headers_only && header.starts_with("*** Environment ID:") {
            return Err(
                "Codex apply_patch environment routing is not supported by the local edit guard"
                    .into(),
            );
        }
        let next = HEADERS
            .iter()
            .find_map(|&(prefix, next)| header.strip_prefix(prefix).map(|p| (p, next)));
        if let Some((p, next)) = next {
            if hunk == Hunk::Update && !empty_updates && matches!(chunk, Chunk::None | Chunk::Empty)
            {
                return Err(invalid());
            }
            path(p)?;
            hunk = next;
            chunk = Chunk::None;
            moved = false;
            continue;
        }
        if headers_only {
            if let Some(p) = header.strip_prefix("*** Move to: ") {
                path(p)?;
            }
            continue;
        }
        match hunk {
            Hunk::Add if line.starts_with('+') => {}
            Hunk::Update => {
                if chunk == Chunk::None
                    && !moved
                    && let Some(p) = header.strip_prefix("*** Move to: ")
                {
                    path(p)?;
                    moved = true;
                } else if header == "@@" || header.starts_with("@@ ") {
                    if chunk == Chunk::Empty {
                        return Err(invalid());
                    }
                    chunk = Chunk::Empty;
                } else if header == "*** End of File" {
                    if chunk != Chunk::Lines {
                        return Err(invalid());
                    }
                    chunk = Chunk::End;
                } else if chunk == Chunk::End {
                    if !header.is_empty() {
                        return Err(invalid());
                    }
                } else if line.is_empty() || line.starts_with([' ', '+', '-']) {
                    chunk = Chunk::Lines;
                } else {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    if hunk == Hunk::Update && !empty_updates && matches!(chunk, Chunk::None | Chunk::Empty) {
        return Err(invalid());
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_whitespace_matches_codex_without_trimming_the_path_again() {
        let patch = " \r\n *** Begin Patch \r\n  *** Add File:  leading name.txt  \r\n\
            +body\r\n *** Delete File: /absolute/name \r\n *** End Patch \r\n";
        assert_eq!(
            patch_paths(patch).expect("paths"),
            [" leading name.txt", "/absolute/name"]
        );
    }

    #[test]
    fn patch_like_content_is_not_a_file_header() {
        let patch = "*** Begin Patch\n*** Add File: a\n+*** Delete File: secret\n\
            *** Update File: b\n@@\n *** Delete File: context-only\n\
            +*** Add File: content-only\n-*** Move to: removed-content\n\
            *** End of File\n\n*** End Patch";
        assert_eq!(patch_paths(patch).expect("paths"), ["a", "b"]);
    }

    #[test]
    fn context_without_at_markers_and_empty_add_are_valid() {
        let patch = "*** Begin Patch\n*** Add File: empty\n*** Update File: existing\n\
            line\n*** End Patch";
        assert!(patch_paths(patch).is_err(), "unmarked text is not context");
        let patch = "*** Begin Patch\n*** Add File: empty\n*** Update File: existing\n\n context\n+line\n*** End Patch";
        assert_eq!(patch_paths(patch).expect("paths"), ["empty", "existing"]);
        assert!(
            patch_paths("*** Begin Patch\n*** End Patch")
                .expect("empty patch")
                .is_empty()
        );
    }

    #[test]
    fn malformed_patches_never_return_a_partial_write_set_or_echo_content() {
        for body in [
            "*** Add File: ",
            "*** Add File: a\nPRIVATE_CONTENT",
            "*** Delete File: a\n+PRIVATE_CONTENT",
            "*** Update File: a",
            "*** Update File: a\n@@",
            "*** Update File: a\n@@\n@@\n+x",
            "*** Update File: a\n*** Move to: ",
            "*** Update File: a\n*** Move to: b\n*** Move to: c\n+x",
            "*** Add File: a\n+x\n*** Move to: b",
            "*** Update File: a\n+x\n*** End of File\n+PRIVATE_CONTENT",
            "*** Update File: a\n@@\n*** Delete File: b",
            "*** Add File: a\0PRIVATE_CONTENT\n+x",
            "*** Begin Patch\n*** Delete File: b",
            "*** End Patch\n*** Delete File: b",
        ] {
            let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
            let err = patch_paths(&patch).expect_err("invalid");
            assert!(!err.contains("PRIVATE_CONTENT"));
        }
        for patch in ["", "PRIVATE_CONTENT", "*** Begin Patch\n*** Delete File: a"] {
            assert!(patch_paths(patch).is_err());
        }
    }

    #[test]
    fn remote_environment_routing_is_not_a_local_write_set() {
        let patch = "*** Begin Patch\n*** Environment ID: other\n*** Delete File: a\n*** End Patch";
        assert!(
            patch_paths(patch)
                .expect_err("remote")
                .contains("environment routing")
        );
    }

    #[test]
    fn codex_lenient_literal_heredoc_wrappers_are_supported() {
        for opener in ["<<EOF", "<<'EOF'", "<<\"EOF\""] {
            let patch =
                format!("{opener}\n*** Begin Patch\n*** Delete File: a\n*** End Patch\nEOF\n");
            assert_eq!(patch_paths(&patch).expect("heredoc"), ["a"]);
        }
    }

    #[test]
    fn codex_lenient_heredoc_accepts_an_indented_or_prefixed_eof_suffix() {
        // 0.164.0 checks ends_with("EOF"), not equality, on the last line.
        for closer in ["  EOF", "prefixEOF"] {
            let patch =
                format!("<<'EOF'\n*** Begin Patch\n*** Delete File: a\n*** End Patch\n{closer}\n");
            assert_eq!(patch_paths(&patch).expect("lenient terminator"), ["a"]);
        }
    }

    #[test]
    fn only_opencodes_entry_point_reads_an_update_with_no_change() {
        let patch = "*** Begin Patch\n*** Update File: c.rs\n*** Move to: d.rs\n\
            *** Update File: a.rs\n@@\n*** Add File: b.rs\n+z\n*** Update File: e.rs\n*** End Patch";
        assert!(patch_paths(patch).is_err());
        assert_eq!(
            patch_paths_allowing_empty_updates(patch).expect("lenient"),
            ["c.rs", "d.rs", "a.rs", "b.rs", "e.rs"]
        );
        // Everything else stays refused, never read as no paths.
        for bad in [
            "*** Begin Patch\n*** Update File: a\n@@\n@@\n+x\n*** End Patch",
            "*** Begin Patch\n*** Add File: a\nPRIVATE_CONTENT\n*** End Patch",
            "*** Update File: a",
        ] {
            let err = patch_paths_allowing_empty_updates(bad).expect_err(bad);
            assert!(!err.contains("PRIVATE_CONTENT"));
        }
    }
}
