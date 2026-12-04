use std::path::Path;

use mdkg_format::{Code, program::BIN};
use mdkg_graph::GraphError;

use super::{Args, fetched_graph};

/// What the clone's remote-tracking refs say about a graph it hasn't
/// adopted: none, one (`refs/remotes/...` whose tip has a committed
/// config), or git couldn't say.
#[derive(Debug)]
pub enum Fetched {
    None,
    /// A fetched graph: `graph`, the ref a ref-mode clone would adopt
    /// (else the default branch), and `default`, a remote's default branch
    /// holding the graph, the branch a checkout-mode team merges.
    Graph {
        graph: String,
        default: Option<String>,
    },
    Unknown,
}

/// The ref personal setup adopts, the only one a hint names a command for.
pub(super) const PERSONAL_REF: &str = "refs/remotes/origin/mdkg-sync";
pub(super) const LEGACY_PERSONAL_REF: &str = "refs/remotes/origin/mdkg-graph";

impl Fetched {
    /// How to adopt it: personal setup for either of origin's graph refs; for any
    /// other ref, which setup fits isn't certain, so install's help.
    pub(super) fn adopt(refname: Option<&str>) -> String {
        if matches!(refname, Some(PERSONAL_REF | LEGACY_PERSONAL_REF)) {
            format!("run `{BIN} install --setup personal`")
        } else {
            format!(
                "adopt it with `{BIN} install --setup <personal|professional>` (see `{BIN} install \
                 --help` for the setup whose remote and branch hold it)"
            )
        }
    }
}

impl Fetched {
    /// Both ways to get the graph, since a fetched graph doesn't say which
    /// mode the team uses: a checkout-mode team merges it into its code,
    /// so a branch that predates it switches to or merges the default
    /// branch; a ref-mode team keeps it on a ref, which install adopts.
    /// With no `graph` (git couldn't say), install's help.
    fn routes(graph: Option<&str>, default: Option<&str>) -> String {
        let branch = match default {
            Some(d) => {
                // `refs/remotes/<remote>/<branch>`: a remote HEAD's
                // remote has no `/`, so the rest is the branch.
                let short = d
                    .strip_prefix("refs/remotes/")
                    .and_then(|rest| rest.split_once('/'))
                    .map_or(d, |(_, b)| b);
                let d = mdkg_format::shell::hint_word(d);
                format!(
                    "merge {d} (`git merge {d}`), or switch to {} once it's up to date with {d}",
                    mdkg_format::shell::hint_word(short)
                )
            }
            None => "switch to or merge your team's default branch".to_owned(),
        };
        format!(
            "if your team merges the graph into its code (checkout mode), {branch}; if it keeps \
             the graph on a ref of its own (ref mode), {}",
            Fetched::adopt(graph)
        )
    }

    /// The ref named as found: the default branch when it holds the graph.
    fn found<'a>(graph: &'a str, default: Option<&'a str>) -> &'a str {
        default.unwrap_or(graph)
    }
}

/// The hint for a folder with no config: adopt the fetched graph if the
/// clone has one, else start a graph or look elsewhere.
pub fn missing_config_hint(root: &Path, limit: usize) -> String {
    match fetched_graph(root, limit) {
        Fetched::None => {
            format!("run from the repository root, pass --root <path>, or run `{BIN} init`")
        }
        Fetched::Graph { graph, default } => format!(
            "this clone fetched a graph on {}, which it hasn't adopted (`{BIN} init` would start \
             a second graph): {}",
            mdkg_format::shell::hint_word(Fetched::found(&graph, default.as_deref())),
            Fetched::routes(Some(&graph), default.as_deref())
        ),
        Fetched::Unknown => format!(
            "run from the repository root or pass --root <path>; git couldn't list this clone's \
             fetched refs, so check `git for-each-ref refs/remotes` for a graph before `{BIN} \
             init --new-graph`: {}",
            Fetched::routes(None, None)
        ),
    }
}

/// Init starts no second graph beside a fetched one unless `--new-graph`
/// asks for it: the clone's first step is adopting the graph. When git
/// can't say, init refuses too.
pub(super) fn refuse_fork(root: &Path, args: &Args<'_>) -> Result<(), GraphError> {
    if args.new_graph {
        return Ok(());
    }
    let limit = crate::setup::entry_limit(args.env());
    let (message, hint) = match fetched_graph(root, limit) {
        Fetched::None => return Ok(()),
        Fetched::Graph { graph, default } => (
            format!(
                "{} holds a graph of this repository, and init would start a second one",
                mdkg_format::shell::hint_word(Fetched::found(&graph, default.as_deref()))
            ),
            format!(
                "{}; or `{BIN} init --new-graph` to start another graph anyway",
                Fetched::routes(Some(&graph), default.as_deref())
            ),
        ),
        Fetched::Unknown => (
            "git couldn't list this clone's fetched refs, so init can't tell whether it would \
             start a second graph"
                .to_owned(),
            format!(
                "check `git for-each-ref refs/remotes` for a graph: {}; or run `{BIN} init \
                 --new-graph` to start one anyway",
                Fetched::routes(None, None)
            ),
        ),
    };
    Err(GraphError::usage(Code::InitGraphFetched, message).with_hint(hint))
}
