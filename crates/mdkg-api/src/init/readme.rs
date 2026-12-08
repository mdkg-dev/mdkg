//! Generated `.mdkg/README.md` guides and stock-template recognition for
//! checkout-to-ref conversion.

use super::INIT_README;

/// Ref mode's "Start agents" section, in place of the checkout's.
const REF_START: &str = include_str!("../init_readme_ref.md");

/// Which setup a recognized stock ref-mode `.mdkg/README.md` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockRefGuide {
    /// Local / personal ref-mode guide (shared integrations committed).
    Local,
    /// Professional ref-mode guide (all projected integrations stay local).
    Professional,
}

fn replace_once_exact(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "stock README anchor missing: {from:?}");
    text.replacen(from, to, 1)
}

/// Prior release stock checkout READMEs (0.7.7 and 0.7.6) that shipped before
/// `.claude/settings.local.json` and `mdkg-sync` updates, so converting an
/// unchanged checkout guide from an earlier release still replaces it cleanly
/// with the ref-mode guide instead of flagging it as customized.
fn prior_stock_checkout_readmes() -> [String; 2] {
    // 0.7.7: named `.claude/settings.json` in the Claude hook row.
    let v077 = replace_once_exact(
        INIT_README,
        "structured-edit lease checks in `.claude/settings.local.json`.",
        "structured-edit lease checks in `.claude/settings.json`.",
    );
    // 0.7.6: named `mdkg-graph` before the default graph branch became `mdkg-sync`.
    let v076 = replace_once_exact(
        &replace_once_exact(
            &v077,
            "only on `mdkg-sync` until you",
            "only on `mdkg-graph` until you",
        ),
        "Merge `mdkg-sync` with a merge commit:",
        "Merge `mdkg-graph` with a merge commit:",
    );
    [v077, v076]
}

/// Historical stock ref-mode guides shipped before the current local/professional
/// guides:
/// - `dd607c279`: updated `.claude/settings.local.json` + `.git/info/exclude`,
///   before the local-hooks note in `init_readme_ref.md`.
/// - `0.7.7` / `262c48fec` (`94bae4f2c`): `.claude/settings.json`, `.gitignore`
///   worktree guidance, `mdkg-sync`, and pre-local-hooks `init_readme_ref.md`.
/// - `0.7.6` (`c2f82bd9e`): same as `0.7.7`, naming `refs/heads/mdkg-graph`.
fn prior_stock_local_ref_readmes() -> [String; 3] {
    let current_local = ref_readme_for(Some(crate::setup::Setup::Local));
    let v_dd607 = replace_once_exact(
        &replace_once_exact(
            &current_local,
            "Run install to project the enabled integrations into\n\
             the code checkout: review and commit shared integration files through your\n\
             normal Git workflow, while generated per-user hook files (such as a newly\n\
             created `.claude/settings.local.json`) stay local and ignored via\n\
             `.git/info/exclude`.",
            "Run install to project the enabled integrations into\n\
             the code checkout, and review and commit those files through your normal\n\
             Git workflow.",
        ),
        "Commit[Commit shared integrations; keep local hooks excluded]",
        "Commit[Commit project integrations]",
    );
    let v077 = replace_once_exact(
        &replace_once_exact(
            &v_dd607,
            "structured-edit lease checks in `.claude/settings.local.json`.",
            "structured-edit lease checks in `.claude/settings.json`.",
        ),
        "Worktree creation adds `/.worktrees/` to the common `.git/info/exclude`;\n\
         init leaves `.gitignore` alone.",
        "Worktree creation adds `/.worktrees/` to `.gitignore`;\n\
         init leaves `.gitignore` alone.",
    );
    let v076 = replace_once_exact(
        &v077,
        "git show refs/heads/mdkg-sync:.mdkg/README.md",
        "git show refs/heads/mdkg-graph:.mdkg/README.md",
    );
    [v_dd607, v077, v076]
}

/// Whether `text` matches the current or a previously shipped unchanged stock
/// checkout `.mdkg/README.md` (with CRLF normalized).
pub fn is_stock_checkout_readme(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n");
    if normalized == INIT_README {
        return true;
    }
    prior_stock_checkout_readmes().contains(&normalized)
}

/// Which setup's stock ref-mode `.mdkg/README.md` `text` matches (current
/// local or professional guide, or a prior release's shipped ref guide), if any.
pub fn stock_ref_guide(text: &str) -> Option<StockRefGuide> {
    let normalized = text.replace("\r\n", "\n");
    if normalized == ref_readme_for(Some(crate::setup::Setup::Professional)) {
        return Some(StockRefGuide::Professional);
    }
    if normalized == ref_readme_for(Some(crate::setup::Setup::Local))
        || prior_stock_local_ref_readmes().contains(&normalized)
    {
        return Some(StockRefGuide::Local);
    }
    None
}

/// Whether `text` matches any stock ref-mode `.mdkg/README.md` (current local
/// or professional guide, or prior shipped ref guides from 0.7.6/0.7.7/0.7.8).
pub fn is_stock_ref_readme(text: &str) -> bool {
    stock_ref_guide(text).is_some()
}

/// The guide ref mode commits to the graph ref: [`INIT_README`] with its
/// "Start agents" section (a graph checkout, merges into `main`) replaced
/// by ref mode's (publishes to the graph ref, no merge), and its skill
/// steps replaced: in ref mode install refreshes the mirrors from the
/// graph ref, `skills sync` refuses there, and `skills add` publishes to
/// the graph ref. It opens with a lead for agents, who find no `.mdkg`
/// folder in a ref-mode checkout to tell them the project uses mdkg.
pub fn ref_readme() -> String {
    ref_readme_for(None)
}

/// The guide ref mode commits to the graph ref for `setup`: [`ref_readme`],
/// with professional setup's local-only integration guidance (projected files
/// stay excluded via `.git/info/exclude` instead of being committed).
pub fn ref_readme_for(setup: Option<crate::setup::Setup>) -> String {
    const REPLACED: [(&str, &str); 5] = [
        (
            "# Project memory and agent setup\n\n",
            "# Project memory and agent setup\n\n\
             Agents: read `mdkg skills show mdkg-workflow` before any task (in a\n\
             launcher turn, `\"$MDKG_BIN\" skills show mdkg-workflow`). Never run\n\
             `mdkg init` in an existing clone: it would start a second graph.\n\n",
        ),
        (
            "Worktree creation adds `/.worktrees/` to `.gitignore`;\n\
             init leaves `.gitignore` alone.",
            "Worktree creation adds `/.worktrees/` to the common `.git/info/exclude`;\n\
             init leaves `.gitignore` alone.",
        ),
        ("\nmdkg skills sync\nmdkg doctor\n", "\nmdkg doctor\n"),
        (
            "Edit canonical skills in\n`.mdkg/skills/`, then run `mdkg skills sync` to refresh \
             the enabled mirrors.\n",
            "Canonical skills are in\n`.mdkg/skills/` on the graph ref, not in this checkout. \
             `mdkg install`\nrefreshes the enabled mirrors from the graph ref; `mdkg skills \
             sync` refuses\nhere.\n",
        ),
        (
            "With\n`--graph-only`, the skill is omitted; add it later with\n`mdkg skills add \
             mdkg-workflow`.\n",
            "With\n`--graph-only`, the skill is omitted; add it later with\n`mdkg skills add \
             mdkg-workflow`, which publishes it on the graph ref; once a skill\nmirror is \
             enabled (`mdkg install --enable skills:.agents/skills`),\n`mdkg install` \
             mirrors it.\n",
        ),
    ];
    let mut guide = INIT_README.to_owned();
    for (from, to) in REPLACED {
        assert!(guide.contains(from), "the guide has {from:?}");
        guide = guide.replacen(from, to, 1);
    }
    let start = guide
        .find("## Start agents\n")
        .expect("the guide has a Start agents section");
    let end = guide
        .find("## Work with the graph\n")
        .expect("the guide has a Work with the graph section");
    let mut ref_start = REF_START.to_owned();
    if setup == Some(crate::setup::Setup::Professional) {
        const PRO_REPLACED: [(&str, &str); 2] = [
            (
                "Run install to project the enabled integrations into\n\
                 the code checkout: review and commit shared integration files through your\n\
                 normal Git workflow, while generated per-user hook files (such as a newly\n\
                 created `.claude/settings.local.json`) stay local and ignored via\n\
                 `.git/info/exclude`.",
                "Run install to project the enabled integrations into\n\
                 the code checkout: in the professional setup, projected files stay local\n\
                 and are excluded via the common `.git/info/exclude` rather than committed.",
            ),
            (
                "    Install --> Commit[Commit shared integrations; keep local hooks excluded]\n    Commit --> Define[mdkg agents add publishes the definition to the graph ref]",
                "    Install --> Local[Keep projected integrations local via .git/info/exclude]\n    Local --> Define[mdkg agents add publishes the definition to the graph ref]",
            ),
        ];
        for (from, to) in PRO_REPLACED {
            assert!(ref_start.contains(from), "the ref start has {from:?}");
            ref_start = ref_start.replacen(from, to, 1);
        }
    }
    format!("{}{ref_start}\n{}", &guide[..start], &guide[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fnv1a64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    #[test]
    fn recognizes_current_and_historical_stock_checkout_and_ref_readmes() {
        assert!(is_stock_checkout_readme(INIT_README));
        let [v077_checkout, v076_checkout] = prior_stock_checkout_readmes();
        // Exact byte length and FNV-1a digest of the committed 0.7.7 (262c48fec)
        // and 0.7.6 (c2f82bd9e) checkout READMEs so future edits cannot drift silently.
        assert_eq!(v077_checkout.len(), 6295);
        assert_eq!(fnv1a64(v077_checkout.as_bytes()), 0x3faf_ca35_04ba_8066);
        assert_eq!(v076_checkout.len(), 6297);
        assert_eq!(fnv1a64(v076_checkout.as_bytes()), 0xcb9f_dd91_faf7_d5a6);
        for prior in [&v077_checkout, &v076_checkout] {
            assert!(is_stock_checkout_readme(prior));
            assert!(!is_stock_ref_readme(prior));
        }

        // Exact byte length and FNV-1a digest of the committed 0.7.7 (262c48fec)
        // and 0.7.6 (c2f82bd9e) ref-mode READMEs.
        let [_v_dd607_ref, v077_ref, v076_ref] = prior_stock_local_ref_readmes();
        assert_eq!(v077_ref.len(), 6481);
        assert_eq!(fnv1a64(v077_ref.as_bytes()), 0x27d5_819f_816f_4005);
        assert_eq!(v076_ref.len(), 6482);
        assert_eq!(fnv1a64(v076_ref.as_bytes()), 0x5ce9_7514_ee4c_2cf4);

        assert_eq!(stock_ref_guide(&v077_ref), Some(StockRefGuide::Local));
        assert_eq!(stock_ref_guide(&v076_ref), Some(StockRefGuide::Local));
        assert_eq!(
            stock_ref_guide(&ref_readme_for(Some(crate::setup::Setup::Local))),
            Some(StockRefGuide::Local)
        );
        assert_eq!(
            stock_ref_guide(&ref_readme_for(Some(crate::setup::Setup::Professional))),
            Some(StockRefGuide::Professional)
        );
        assert!(is_stock_ref_readme(&v077_ref));
        assert!(is_stock_ref_readme(&v076_ref));
        assert!(!is_stock_ref_readme("# Custom team guide\n"));
        assert!(!is_stock_checkout_readme("# Custom team guide\n"));
    }
}
