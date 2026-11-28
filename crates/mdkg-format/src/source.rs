//! A node's source: the doc it wraps, named by trial extension keys.
//!
//! A knowledge node (`prd`, `edd`, `dec`, `prop` or `rule`) may point at a
//! file or folder held outside the graph. Until a format version promotes
//! them, the pointer is four `x-mdkg.source.*` extension keys, flat
//! strings, so no format or schema version moves:
//!
//! - `x-mdkg.source.name`: the source's name in the lock;
//! - `x-mdkg.source.path`: a file or folder in the source;
//! - `x-mdkg.source.anchor`, optional: a heading slug or a line range;
//! - `x-mdkg.source.digest`: the target's sha256 tree-manifest digest.
//!
//! The pointed-to text is data. It never takes the authority a node can
//! carry, so a `rule` or an accepted `dec` can't have a source
//! ([`refusal`]).

use crate::Code;
use crate::frontmatter::{Frontmatter, Value};

/// The prefix every source key starts with.
pub const PREFIX: &str = "x-mdkg.source.";
pub const NAME: &str = "x-mdkg.source.name";
pub const PATH: &str = "x-mdkg.source.path";
pub const ANCHOR: &str = "x-mdkg.source.anchor";
pub const DIGEST: &str = "x-mdkg.source.digest";
/// The source keys, in the order they're described.
pub const KEYS: &[&str] = &[NAME, PATH, ANCHOR, DIGEST];

/// The knowledge types: the ones a source key may sit on.
pub const KNOWLEDGE_TYPES: &[&str] = &["prd", "edd", "dec", "prop", "rule"];

/// A node's source keys, as stored. A key that isn't a string (a list or
/// a boolean) reads as absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    pub name: Option<String>,
    pub path: Option<String>,
    pub anchor: Option<String>,
    pub digest: Option<String>,
}

/// Whether the frontmatter has any `x-mdkg.source.*` key.
pub fn has_source(fm: &Frontmatter) -> bool {
    fm.keys().any(|k| k.starts_with(PREFIX))
}

/// The source keys a node carries, or `None` when it has none.
pub fn read(fm: &Frontmatter) -> Option<Source> {
    if !has_source(fm) {
        return None;
    }
    let get = |key: &str| match fm.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    Some(Source {
        name: get(NAME),
        path: get(PATH),
        anchor: get(ANCHOR),
        digest: get(DIGEST),
    })
}

/// Why a node of `node_type` with `status` can't carry source keys, as a
/// code and a message, or `None` when it may. A `rule` binds whoever reads
/// it and an accepted `dec` settles a question, so neither may wrap text
/// whose bytes another party controls. Other non-knowledge types never
/// carry one.
pub fn refusal(node_type: &str, status: Option<&str>) -> Option<(Code, String)> {
    if node_type == "rule" {
        return Some((
            Code::SourceAuthorityNode,
            "a rule can't carry x-mdkg.source.* keys: wrapped text never takes a rule's authority"
                .to_string(),
        ));
    }
    if node_type == "dec" && status.is_some_and(|s| s.eq_ignore_ascii_case("accepted")) {
        return Some((
            Code::SourceAuthorityNode,
            "an accepted dec can't carry x-mdkg.source.* keys: wrapped text never takes a decision's authority"
                .to_string(),
        ));
    }
    if !KNOWLEDGE_TYPES.contains(&node_type) {
        return Some((
            Code::SourceWrongType,
            format!(
                "a {node_type} can't carry x-mdkg.source.* keys: only {} may",
                KNOWLEDGE_TYPES.join(", ")
            ),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fm(pairs: &[(&str, Value)]) -> Frontmatter {
        let mut fm = Frontmatter::default();
        for (k, v) in pairs {
            fm.insert(*k, v.clone());
        }
        fm
    }

    #[test]
    fn reads_the_four_keys_and_nothing_else() {
        let s = |v: &str| Value::String(v.to_string());
        let with = fm(&[
            ("title", s("t")),
            (NAME, s("docs")),
            (PATH, s("guide/intro.md")),
            (ANCHOR, s("getting-started")),
            (DIGEST, s("sha256:00")),
        ]);
        assert_eq!(
            read(&with),
            Some(Source {
                name: Some("docs".into()),
                path: Some("guide/intro.md".into()),
                anchor: Some("getting-started".into()),
                digest: Some("sha256:00".into()),
            })
        );
        assert_eq!(read(&fm(&[("title", s("t"))])), None);
        assert_eq!(read(&fm(&[("x-mdkg.other", s("v"))])), None);
        // A key that isn't a string reads as absent, but still counts.
        let listed = fm(&[(PATH, Value::List(vec!["a".into()]))]);
        assert!(has_source(&listed));
        assert_eq!(read(&listed), Some(Source::default()));
    }

    #[test]
    fn only_knowledge_types_without_authority_may_carry_one() {
        for t in ["prd", "edd", "prop"] {
            assert_eq!(refusal(t, None), None, "{t}");
        }
        for status in ["proposed", "rejected", "superseded"] {
            assert_eq!(refusal("dec", Some(status)), None, "{status}");
        }
        assert_eq!(refusal("dec", None), None);
        let code = |t: &str, s: Option<&str>| refusal(t, s).map(|(c, _)| c);
        assert_eq!(code("rule", None), Some(Code::SourceAuthorityNode));
        assert_eq!(
            code("dec", Some("accepted")),
            Some(Code::SourceAuthorityNode)
        );
        assert_eq!(
            code("dec", Some("Accepted")),
            Some(Code::SourceAuthorityNode)
        );
        for t in ["task", "goal", "checkpoint", "archive", "manifest"] {
            assert_eq!(code(t, Some("todo")), Some(Code::SourceWrongType), "{t}");
        }
    }
}
