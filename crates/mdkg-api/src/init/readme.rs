//! Generated `.mdkg/README.md` guides and stock-template recognition for
//! checkout-to-ref conversion.

use super::INIT_README;

/// Ref mode's "Start agents" section, in place of the checkout's.
const REF_START: &str = include_str!("../init_readme_ref.md");

const CHECKOUT_LOCALIZE: &str = "\n\nTo move shared work to local storage (checkout mode only),\n";
const REF_LOCALIZE: &str = "\n\nMoving shared work to local storage requires checkout mode.\n";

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

/// A graph-only init's checkout guide opens with the skills it left out
/// and how to add each, in place of the opening every other guide has.
const GRAPH_ONLY_OPENING: &str = include_str!("../init_readme_graph_only.md");

/// A graph-only init's ref guide: a lead that adds the workflow skill
/// before showing it, and the same opening, published on the graph ref.
const GRAPH_ONLY_REF_OPENING: &str = include_str!("../init_readme_graph_only_ref.md");

/// `guide` with what's between its title and its first section (its
/// lead, if any, and its opening) replaced by `opening`.
fn with_opening(guide: &str, opening: &str) -> String {
    const TITLE: &str = "# Project memory and agent setup\n\n";
    const FIRST: &str = "## Where things live\n";
    assert!(guide.starts_with(TITLE), "the guide has its title");
    let end = guide.find(FIRST).expect("the guide has its first section");
    format!("{TITLE}{opening}\n{}", &guide[end..])
}

/// The checkout guide `mdkg init` writes: [`INIT_README`], or with
/// `graph_only` the same opening instead with the shipped skills it left
/// out and how to add each.
pub fn checkout_readme(graph_only: bool) -> String {
    if graph_only {
        with_opening(INIT_README, GRAPH_ONLY_OPENING)
    } else {
        INIT_README.to_owned()
    }
}

/// Restore the shared 0.7.9 wording for exact stock guide comparisons.
fn v079_guide(mut guide: String, graph_only: bool) -> String {
    if !graph_only {
        let start = guide.find("guide, and two canonical").expect("skills");
        let end = guide.find("add it later with").expect("skill command");
        guide.replace_range(
            start..end,
            "guide, and the canonical `mdkg-workflow` skill in `skills/`. With\n\
             `--graph-only`, the skill is omitted; ",
        );
        guide = replace_once_exact(&guide, "skills add <name>", "skills add mdkg-workflow");
    }
    let guide = replace_once_exact(
        &guide,
        "The harness can discover both skills when its mirror is",
        "The seeded skill becomes discoverable by a harness when its mirror is",
    );
    let guide = replace_once_exact(
        &guide,
        "Git runs mdkg through `core.hooksPath` and keeps the previous hooks. \
         Pre-commit and pre-push enforce lease and branch rules. Post-commit automatically \
         releases eligible path leases for committed work with no remaining edits.",
        "git's own pre-commit and pre-push run mdkg's rules (protected branches, staged files \
         without a lease), through `core.hooksPath`; the hooks it named before keep running. \
         It changes every commit in the checkout.",
    );
    replace_once_exact(
        &guide,
        CHECKOUT_LOCALIZE,
        " To convert an existing shared graph to local work,\n",
    )
}

fn v079_checkout_readme(graph_only: bool) -> String {
    v079_guide(checkout_readme(graph_only), graph_only)
}

fn v079_ref_readme(setup: crate::setup::Setup, graph_only: bool) -> String {
    let mut guide = ref_readme_for_init(Some(setup), graph_only);
    let start = guide
        .find("Workers need a first code commit")
        .expect("base");
    let end = guide.find("Keep `mdkg`").expect("setup");
    guide.replace_range(start..end, "");
    let start = guide.find("if ! git rev-parse").expect("first commit");
    let end = guide.find("mdkg install\n").expect("install");
    guide.replace_range(start..end, "");
    let footer = INIT_README.find(CHECKOUT_LOCALIZE).expect("footer");
    v079_guide(
        replace_once_exact(&guide, REF_LOCALIZE, &INIT_README[footer..]),
        graph_only,
    )
}

/// The 0.7.8 checkout guide predates the default-branch step and
/// the new label on the all-integrations example.
fn v078_checkout_readme() -> String {
    replace_once_exact(
        &replace_once_exact(
            &replace_once_exact(
                &v079_checkout_readme(false),
                "For all harness integrations together (every row above but `hooks:git`):\n",
                "For all integrations together:\n",
            ),
            "launch from that checkout. Install creates the graph\n\
             checkout from `main`: if the project's default branch is another, name it\n\
             first with `git config mdkg.mainRef <branch>`. For example, using Claude:\n",
            "launch from that checkout. For example, using Claude:\n",
        ),
        "# Only when the default branch isn't main: git config mdkg.mainRef <branch>\n",
        "",
    )
}

/// The guide an init before the 0.7.9 audit fixes wrote, with or without
/// `--graph-only` (0.7.8's checkout guide): a stopped init's copy, whole
/// or staged, is resumed and replaced by the current guide.
pub(crate) fn previous_checkout_readme() -> String {
    v078_checkout_readme()
}

/// The 0.7.8 ref guide for `setup` from this one: the same edits to the
/// shared text, and its one-shot example with no `--as`.
fn v078_ref_readme(setup: crate::setup::Setup) -> String {
    replace_once_exact(
        &replace_once_exact(
            &v079_ref_readme(setup, false),
            "For all harness integrations together (every row above but `hooks:git`):\n",
            "For all integrations together:\n",
        ),
        "new mail; send the agent its task through mdkg mail. For a manual pass that\n\
         exits afterward, send and launch as two different actors (both default to\n\
         this checkout's folder name):\n\
         \n\
         ```sh\n\
         mdkg msg send --as lead --to worker --kind handoff --text \"Start on the next task\"\n\
         mdkg agents up worker --once --as launcher\n\
         ```\n\
         \n\
         `mdkg agents status` shows",
        "new mail; send the agent its task through mdkg mail. Use\n\
         `mdkg agents up worker --once` for a manual pass that exits afterward.\n\
         `mdkg agents status` shows",
    )
}

/// Prior release stock checkout READMEs (0.7.8, 0.7.7 and 0.7.6), so
/// converting an unchanged checkout guide from an earlier release still
/// replaces it cleanly with the ref-mode guide instead of flagging it as
/// customized. 0.7.7 and 0.7.6 shipped before the
/// `.claude/settings.local.json` and `mdkg-sync` updates.
fn prior_stock_checkout_readmes() -> [String; 3] {
    let v078 = v078_checkout_readme();
    // 0.7.7: named `.claude/settings.json` in the Claude hook row.
    let v077 = replace_once_exact(
        &v078,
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
    [v078, v077, v076]
}

/// Historical stock ref-mode guides shipped before the current local/professional
/// guides:
/// - `0.7.8` (and 0.7.9 before its audit fixes): before the default-branch
///   step, the harness-integrations label and the one-shot `--as` example.
/// - `dd607c279`: updated `.claude/settings.local.json` + `.git/info/exclude`,
///   before the local-hooks note in `init_readme_ref.md`.
/// - `0.7.7` / `262c48fec` (`94bae4f2c`): `.claude/settings.json`, `.gitignore`
///   worktree guidance, `mdkg-sync`, and pre-local-hooks `init_readme_ref.md`.
/// - `0.7.6` (`c2f82bd9e`): same as `0.7.7`, naming `refs/heads/mdkg-graph`.
fn prior_stock_local_ref_readmes() -> [String; 4] {
    let v078 = v078_ref_readme(crate::setup::Setup::Local);
    let v_dd607 = replace_once_exact(
        &replace_once_exact(
            &v078,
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
    [v078, v_dd607, v077, v076]
}

/// Whether `text` matches the current (either init's) or a previously
/// shipped unchanged stock checkout `.mdkg/README.md` (with CRLF
/// normalized).
pub fn is_stock_checkout_readme(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n");
    if normalized == INIT_README || normalized == checkout_readme(true) {
        return true;
    }
    normalized == v079_checkout_readme(false)
        || normalized == v079_checkout_readme(true)
        || prior_stock_checkout_readmes().contains(&normalized)
}

/// Whether `text` is a stock checkout guide specific to graph-only init.
pub fn is_graph_only_checkout_readme(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n");
    normalized == checkout_readme(true) || normalized == v079_checkout_readme(true)
}

/// Whether converting the checkout guide `text` gives the graph-only ref
/// guide: the current graph-only guide does, and so does a stock guide
/// from before 0.7.9, when full and graph-only init wrote the same one,
/// in a graph without the workflow skill (`has_workflow_skill` is asked
/// only then), so the ref guide's first instruction adds the skill
/// instead of showing a missing one.
pub(crate) fn converts_to_graph_only_ref_guide(
    text: &str,
    has_workflow_skill: impl FnOnce() -> bool,
) -> bool {
    is_graph_only_checkout_readme(text)
        || (prior_stock_checkout_readmes().contains(&text.replace("\r\n", "\n"))
            && !has_workflow_skill())
}

/// Which setup's stock ref-mode `.mdkg/README.md` `text` matches (current
/// local or professional guide, either init's, or a prior release's
/// shipped ref guide), if any.
pub fn stock_ref_guide(text: &str) -> Option<StockRefGuide> {
    use crate::setup::Setup;
    let normalized = text.replace("\r\n", "\n");
    if normalized == ref_readme_for(Some(Setup::Professional))
        || normalized == ref_readme_for_init(Some(Setup::Professional), true)
        || normalized == v079_ref_readme(Setup::Professional, false)
        || normalized == v079_ref_readme(Setup::Professional, true)
        || normalized == v078_ref_readme(Setup::Professional)
    {
        return Some(StockRefGuide::Professional);
    }
    if normalized == ref_readme_for(Some(Setup::Local))
        || normalized == ref_readme_for_init(Some(Setup::Local), true)
        || normalized == v079_ref_readme(Setup::Local, false)
        || normalized == v079_ref_readme(Setup::Local, true)
        || prior_stock_local_ref_readmes().contains(&normalized)
    {
        return Some(StockRefGuide::Local);
    }
    None
}

/// Whether `text` matches any stock ref-mode `.mdkg/README.md` (current local
/// or professional guide, either init's, or prior shipped ref guides from
/// 0.7.6 through 0.7.9).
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
    ref_readme_for_init(setup, false)
}

/// The ref guide for `setup` that an init with or without `graph_only`
/// publishes: [`ref_readme_for`], or with `graph_only` its lead and
/// opening those of a graph started without the shipped skills, so its
/// first instruction adds the skill it then shows.
pub fn ref_readme_for_init(setup: Option<crate::setup::Setup>, graph_only: bool) -> String {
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
            "add it later with\n`mdkg skills add <name>`.\n",
            "add it later with\n`mdkg skills add <name>`, which publishes it on the graph ref; \
             once a skill\nmirror is \
             enabled (`mdkg install --enable skills:.agents/skills`),\n`mdkg install` \
             mirrors it.\n",
        ),
    ];
    let (shared, _) = INIT_README
        .split_once(CHECKOUT_LOCALIZE)
        .expect("checkout footer");
    let mut guide = format!("{shared}{REF_LOCALIZE}");
    for (from, to) in REPLACED {
        assert!(guide.contains(from), "the guide has {from:?}");
        guide = guide.replacen(from, to, 1);
    }
    if graph_only {
        guide = with_opening(&guide, GRAPH_ONLY_REF_OPENING);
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
        use crate::setup::Setup;

        assert!(is_stock_checkout_readme(INIT_README));
        assert!(is_stock_checkout_readme(&checkout_readme(true)));
        // The 0.7.9 graph-only openings are absent from the older guides.
        let checkout = v079_checkout_readme(true);
        assert_eq!(checkout.len(), 6579);
        assert_eq!(fnv1a64(checkout.as_bytes()), 0xe099_0cfa_eaf9_89e4);
        let local = v079_ref_readme(Setup::Local, true);
        assert_eq!(local.len(), 7055);
        assert_eq!(fnv1a64(local.as_bytes()), 0xc9fd_0509_698a_fe87);
        let professional = v079_ref_readme(Setup::Professional, true);
        assert_eq!(professional.len(), 6967);
        assert_eq!(fnv1a64(professional.as_bytes()), 0x62eb_49cd_3cc5_0028);
        for graph_only in [false, true] {
            let previous = v079_checkout_readme(graph_only);
            assert!(is_stock_checkout_readme(&previous));
            assert_eq!(is_graph_only_checkout_readme(&previous), graph_only);
            for setup in crate::setup::Setup::ALL {
                assert_eq!(
                    stock_ref_guide(&v079_ref_readme(setup, graph_only)),
                    stock_ref_guide(&ref_readme_for_init(Some(setup), graph_only))
                );
            }
        }
        let [v078_checkout, v077_checkout, v076_checkout] = prior_stock_checkout_readmes();
        // Exact byte length and FNV-1a digest of the 0.7.8 checkout README
        // (45d9e72b6's too, before the 0.7.9 audit fixes).
        assert_eq!(v078_checkout.len(), 6301);
        assert_eq!(fnv1a64(v078_checkout.as_bytes()), 0x9e70_8eb1_bc9c_f5e3);
        // Exact byte length and FNV-1a digest of the committed 0.7.7 (262c48fec)
        // and 0.7.6 (c2f82bd9e) checkout READMEs so future edits cannot drift silently.
        assert_eq!(v077_checkout.len(), 6295);
        assert_eq!(fnv1a64(v077_checkout.as_bytes()), 0x3faf_ca35_04ba_8066);
        assert_eq!(v076_checkout.len(), 6297);
        assert_eq!(fnv1a64(v076_checkout.as_bytes()), 0xcb9f_dd91_faf7_d5a6);
        for prior in [&v078_checkout, &v077_checkout, &v076_checkout] {
            assert!(is_stock_checkout_readme(prior));
            assert!(!is_stock_ref_readme(prior));
        }

        // Exact byte length and FNV-1a digest of the committed 0.7.7 (262c48fec)
        // and 0.7.6 (c2f82bd9e) ref-mode READMEs.
        let [v078_ref, _v_dd607_ref, v077_ref, v076_ref] = prior_stock_local_ref_readmes();
        assert_eq!(v077_ref.len(), 6481);
        assert_eq!(fnv1a64(v077_ref.as_bytes()), 0x27d5_819f_816f_4005);
        assert_eq!(v076_ref.len(), 6482);
        assert_eq!(fnv1a64(v076_ref.as_bytes()), 0x5ce9_7514_ee4c_2cf4);
        // And of the 0.7.8 local and professional ref READMEs.
        assert_eq!(v078_ref.len(), 6680);
        assert_eq!(fnv1a64(v078_ref.as_bytes()), 0x8b23_0aff_46a2_d0b1);
        let v078_pro = v078_ref_readme(crate::setup::Setup::Professional);
        assert_eq!(v078_pro.len(), 6592);
        assert_eq!(fnv1a64(v078_pro.as_bytes()), 0x3f2e_a729_a4d9_9316);
        assert_eq!(stock_ref_guide(&v078_ref), Some(StockRefGuide::Local));
        assert_eq!(
            stock_ref_guide(&v078_pro),
            Some(StockRefGuide::Professional)
        );
        for setup in [
            crate::setup::Setup::Local,
            crate::setup::Setup::Professional,
        ] {
            let graph_only = ref_readme_for_init(Some(setup), true);
            assert!(is_stock_ref_readme(&graph_only));
            assert!(!is_stock_checkout_readme(&graph_only));
            assert_eq!(
                stock_ref_guide(&graph_only),
                stock_ref_guide(&ref_readme_for(Some(setup)))
            );
        }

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

    /// A graph-only init's guides name both shipped skills with both add
    /// commands, and the ref guide adds the workflow skill before showing
    /// it; every other guide keeps its opening and lead.
    #[test]
    fn graph_only_guides_add_both_shipped_skills_first() {
        use crate::setup::Setup;
        let adds = "mdkg skills add mdkg-workflow\nmdkg skills add mdkg-capability-advisor\n";
        let checkout = checkout_readme(true);
        assert!(checkout.contains(adds), "{checkout}");
        assert!(!checkout.contains("the skill is omitted"));
        assert!(!checkout.contains("skips both skills"));
        assert!(is_graph_only_checkout_readme(&checkout));
        assert!(!is_graph_only_checkout_readme(INIT_README));
        // The current guides say which init wrote them, whatever the graph
        // holds.
        for skill in [true, false] {
            assert!(converts_to_graph_only_ref_guide(&checkout, || skill));
            assert!(!converts_to_graph_only_ref_guide(INIT_README, || skill));
        }
        let (opening, _) = INIT_README.split_once("\n## ").expect("opening");
        assert!(opening.contains("`--graph-only` skips both skills"));
        assert!(opening.contains(
            "- `mdkg-workflow` explains how to claim, coordinate and finish work.\n\
             - `mdkg-capability-advisor` matches your goal to built-in mdkg commands.\n"
        ));
        for setup in [None, Some(Setup::Local), Some(Setup::Professional)] {
            let guide = ref_readme_for_init(setup, true);
            assert!(guide.contains(adds), "{guide}");
            assert!(guide.contains("publish them on the graph ref"));
            let first_add = guide.find("`mdkg skills add mdkg-workflow`").expect("add");
            let first_show = guide.find("skills show").expect("show");
            assert!(first_add < first_show, "{guide}");
            // Everything after the opening is the full init's ref guide.
            let full = ref_readme_for(setup);
            assert!(full.starts_with(
                "# Project memory and agent setup\n\nAgents: read `mdkg skills show mdkg-workflow`"
            ));
            let tail = |g: &str| g[g.find("## Where things live").expect("section")..].to_owned();
            assert_eq!(tail(&guide), tail(&full));
        }
    }

    /// Before 0.7.9 full and graph-only init wrote the same guide, so a
    /// historical stock guide is a graph-only one exactly when its graph
    /// has no workflow skill; the current full guide never is (R1, N1).
    #[test]
    fn a_historical_guide_is_graph_only_without_the_workflow_skill() {
        for prior in prior_stock_checkout_readmes() {
            assert!(converts_to_graph_only_ref_guide(&prior, || false));
            assert!(converts_to_graph_only_ref_guide(
                &prior.replace('\n', "\r\n"),
                || false
            ));
            assert!(!converts_to_graph_only_ref_guide(&prior, || true));
            // The public check still names only the current guide.
            assert!(!is_graph_only_checkout_readme(&prior));
        }
        // A guide that's no historical stock one never asks for the skill.
        for (text, want) in [
            (INIT_README.to_owned(), false),
            (checkout_readme(true), true),
            ("# Custom\n".to_owned(), false),
        ] {
            assert_eq!(
                converts_to_graph_only_ref_guide(&text, || panic!("asked for {text:?}")),
                want,
                "{text:?}"
            );
        }
    }

    /// The recipes run as written: the checkout recipe names the default
    /// branch before install, the ref one-shot sends and launches as two
    /// actors, and the all-together example says it's the harness ones.
    #[test]
    fn the_recipes_state_their_prerequisites() {
        let install = INIT_README.find("\nmdkg install\n").expect("install");
        let main_ref = INIT_README
            .find("git config mdkg.mainRef <branch>")
            .expect("mainRef");
        assert!(main_ref < install);
        assert!(INIT_README.contains("For all harness integrations together"));
        assert!(!INIT_README.contains("For all integrations together"));
        let all = INIT_README
            .lines()
            .find(|l| l.starts_with("mdkg install --enable agents-md,"))
            .expect("all-together line");
        assert!(!all.contains("hooks:git"));
        let localize = "checkout mode only),\nreview `mdkg work localize --dry-run`";
        assert!(INIT_README.contains(localize));
        for setup in crate::setup::Setup::ALL.map(Some).into_iter().chain([None]) {
            let guide = ref_readme_for(setup);
            assert!(!guide.contains("work localize"));
            assert!(guide.contains("requires checkout mode"));
            assert!(!guide.contains("git config mdkg.mainRef <branch>"));
            assert!(!guide.contains(".worktrees/graph"));
            let mut rest = guide.as_str();
            for step in [
                "first code commit",
                "git config mdkg.mainRef <ref>",
                "run.no_base",
                concat!("git ", "commit --allow-empty"),
                "\nmdkg install\n",
                "mdkg agents add worker",
                "mdkg agents up worker\n",
                "mdkg msg send --as lead --to worker",
                "mdkg agents up worker --once --as launcher",
            ] {
                rest = rest.split_once(step).expect(step).1;
            }
        }
    }
}
