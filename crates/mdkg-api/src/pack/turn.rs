use std::fmt::Write as _;

use mdkg_format::{program::BIN, source_anchor::heading_spans};
use mdkg_graph::{IndexNode, requirements};
use mdkg_index::pack::{self, Included, Profile, estimate_tokens};

use super::PackData;
use crate::shown::shown_body;

pub(super) fn build(node: &IndexNode, budget: usize) -> PackData {
    let body = pack::normalize_markdown(&node.body);
    let headings = heading_spans(&body);
    let section = |name: &str| {
        let (i, heading) = headings
            .iter()
            .enumerate()
            .find(|(_, h)| h.text.eq_ignore_ascii_case(name))?;
        let end = headings[i + 1..]
            .iter()
            .find(|h| h.level <= heading.level || matches!(name, "Goal" | "Summary"))
            .map_or(body.len(), |h| h.span.start);
        let text = pack::body_text(&body[heading.span.end..end]);
        (!text.is_empty()).then(|| text.to_string())
    };
    let goal = node
        .attributes
        .get("goal_condition")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| section("Goal"))
        .or_else(|| section("Summary"))
        .unwrap_or_else(|| node.title.clone());
    let mut ears = String::new();
    for req in requirements::parse(&body).requirements {
        if !req.retired {
            let _ = writeln!(ears, "- {}: {}", req.id, req.statement);
        }
    }
    let sections = [
        ("Goal", Some(format!("{}\n{goal}", node.qid))),
        ("EARS requirements", Some(ears)),
        ("Out of scope", section("Out of scope")),
        ("Done when", section("Done when")),
        ("Limits", section("Limits")),
        (
            "Friction",
            section("Friction")
                .or_else(|| section("Friction log"))
                .or_else(|| Some(format!("`{BIN} entry list {} --kind issue`", node.id))),
        ),
    ];
    let budget = budget.min(512);
    let (markdown, cut) = render(sections, budget * 4);
    let tokens = estimate_tokens(&markdown);
    PackData {
        profile: Profile::Turn,
        budget,
        tokens,
        nodes: vec![Included {
            qid: node.qid.clone(),
            score: 1.0,
            tokens,
            cut,
        }],
        omitted: 0,
        markdown,
        requirements: Vec::new(),
        sources: Vec::new(),
        omitted_pointer_reads: Vec::new(),
        message: None,
    }
}

fn render<const N: usize>(sections: [(&str, Option<String>); N], limit: usize) -> (String, bool) {
    let sections = sections.map(|(name, text)| {
        let text = pack::normalize_markdown(text.as_deref().unwrap_or_default());
        let text = pack::body_text(&text);
        let text = shown_body(if text.is_empty() { "Undeclared" } else { text });
        (format!("## {name}\n"), pack::closed_markdown(&text))
    });
    let mut markdown = String::from("# Turn contract\n\n");
    let overhead = markdown.len() + sections.iter().map(|(h, _)| h.len() + 2).sum::<usize>();
    let room = limit - overhead;
    let mut lengths = sections.each_ref().map(|(_, text)| text.len());
    lengths.sort_unstable();
    let mut spare = room;
    let mut share = 0;
    for (i, length) in lengths.into_iter().enumerate() {
        share = spare / (N - i);
        if length > share {
            break;
        }
        spare -= length;
    }
    let mut cut = false;
    for (heading, text) in sections {
        markdown.push_str(&heading);
        let (shown, clipped) = pack::fit_markdown(text, share, Profile::Turn);
        markdown.push_str(&shown);
        cut |= clipped;
        markdown.push_str("\n\n");
    }
    (markdown, cut)
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn leaves_room_for_later_sections_after_terminal_escaping() {
        let (text, cut) = render(
            [
                ("Goal", Some("🦀\u{202e}".repeat(800))),
                ("Limits", Some("Keep this.".into())),
            ],
            256,
        );
        assert!(cut && text.len() <= 256, "{} bytes", text.len());
        assert!(!text.contains('\u{202e}'));
        assert!(text.ends_with("## Limits\nKeep this.\n\n"));
    }
}
