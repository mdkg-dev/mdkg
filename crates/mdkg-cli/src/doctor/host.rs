//! Setup checks provided by the mdkg host for its launcher and hook adapters.

use mdkg_api::doctor::{
    Check, CheckContext, CheckPosition, HostCheck, Status, check, plural, tip_text,
};
use mdkg_format::program::BIN;
use mdkg_run::agents::status;
use mdkg_run::harness::Adapted as _;
use mdkg_session::Harness;
use serde_json::Value;
use std::path::Path;

pub(crate) const CHECKS: &[HostCheck] = &[
    HostCheck {
        position: CheckPosition::BeforeMcp,
        run: |context| builds_check(context.root),
    },
    HostCheck {
        position: CheckPosition::BeforeMcp,
        run: |context| progress_check(context.root),
    },
    HostCheck {
        position: CheckPosition::BeforeMcp,
        run: |context| faults_check(context.root),
    },
    HostCheck {
        position: CheckPosition::BeforeTrustedCallers,
        run: |context| env_check(context.root),
    },
    HostCheck {
        position: CheckPosition::BeforeTrustedCallers,
        run: hooks_check,
    },
];

fn progress_check(root: &Path) -> Check {
    match crate::coord::Repo::open(root)
        .and_then(|repo| status::progress_status(&repo.root, &repo.top))
    {
        Ok(records) => {
            let problems: Vec<_> = records
                .iter()
                .filter_map(|r| {
                    r.problem.as_ref().map(|problem| {
                        format!(
                            "{}: {}; {}; metadata {}",
                            r.agent,
                            problem,
                            r.repair.as_deref().unwrap_or("inspect agents status"),
                            r.record.as_ref().map(Value::to_string).unwrap_or_default()
                        )
                    })
                })
                .collect();
            if problems.is_empty() {
                check(
                    "supervisor_progress",
                    Status::Ok,
                    "no interrupted or unreadable supervisor progress",
                )
            } else {
                check("supervisor_progress", Status::Warning, problems.join("; "))
            }
        }
        Err(e) => check("supervisor_progress", Status::Warning, e.diagnostic.message),
    }
}

/// Faults whose send failed, kept for the next loop boundary (A26).
fn faults_check(root: &Path) -> Check {
    let Ok(dir) = mdkg_session::state::run_dir(root) else {
        return check("faults", Status::Skip, "no git common directory");
    };
    match mdkg_run::fault::pending_all(&dir) {
        Ok(agents) if agents.is_empty() => check("faults", Status::Ok, "no pending faults"),
        Ok(agents) => {
            let each: Vec<String> = agents
                .iter()
                .map(|(agent, count)| match count {
                    Ok(n) => format!("{agent}: {}", plural(*n, "pending fault")),
                    Err(e) => format!("{agent}: pending faults unreadable ({})", e.message),
                })
                .collect();
            check("faults", Status::Warning, each.join("; ")).hint(format!(
                "a running supervisor sends them again at its next loop boundary, and `{BIN} \
                 agents up` when it starts"
            ))
        }
        Err(e) => check("faults", Status::Warning, e.message),
    }
}

fn builds_check(root: &Path) -> Check {
    let dir = match mdkg_session::state::run_dir(root) {
        Ok(dir) => dir,
        Err(_) => return check("builds", Status::Skip, "no git common directory"),
    };
    match mdkg_run::builds::live(&dir) {
        Ok(live) => {
            let warnings = live.warnings(&crate::version::build());
            if warnings.is_empty() {
                if live.processes.is_empty() {
                    return check("builds", Status::Ok, "no build inventory yet");
                }
                check(
                    "builds",
                    Status::Ok,
                    format!(
                        "{} registered launcher/MCP process(es); builds agree",
                        live.processes.len()
                    ),
                )
            } else {
                check("builds", Status::Warning, warnings.join("; "))
                    .hint("restart stale launcher and MCP processes after upgrading mdkg")
            }
        }
        Err(e) => check("builds", Status::Warning, e.message).hint(
            "inspect the local run/builds directory; process build records could not be read",
        ),
    }
}

/// Which environment each agent's turns start with, for the agents the
/// config names, the saved ones and the ones a live supervisor runs: the
/// allowlist, the launcher's whole environment (`env.inherit: true`,
/// which warns and names the agent), or an interactive receiver's own
/// session. A supervisor re-execs once its running turns finish after a
/// config change, so the configured mode is what runs; one not confirmed
/// as 0.7.2 or later (0.7.0, 0.7.1, or unregistered) is named, since its
/// turns may inherit. Names only, never values.
fn env_check(root: &Path) -> Check {
    let read = crate::coord::Repo::open(root).and_then(|repo| {
        Ok((
            status::env_modes(&repo.root, &repo.top)?,
            status::unconfirmed_env(&repo.top),
        ))
    });
    let (modes, untracked) = match read {
        Ok(read) => read,
        Err(e) => {
            return check(
                "env",
                Status::Skip,
                format!("agents' config can't be read: {}", e.diagnostic.message),
            );
        }
    };
    env_judge(&modes, &untracked)
}

fn env_judge(modes: &[status::EnvRow], untracked: &[String]) -> Check {
    use status::EnvMode;
    if modes.is_empty() && untracked.is_empty() {
        return check("env", Status::Skip, "no agents configured or running");
    }
    let names = |keep: &dyn Fn(&Result<EnvMode, String>) -> bool| -> Vec<&str> {
        modes
            .iter()
            .filter(|(_, m)| keep(m))
            .map(|(n, _)| n.as_str())
            .collect()
    };
    let inherit = names(&|m| matches!(m, Ok(EnvMode::Inherit)));
    let unreadable = names(&|m| m.is_err());
    let mut hints = Vec::new();
    let mut summary = Vec::new();
    if !inherit.is_empty() {
        summary.push(format!(
            "env.inherit gives the launcher's whole environment to {}",
            inherit.join(", ")
        ));
        hints.push(
            format!("remove env.inherit and name what the agent needs in env.allow (docs/agents.md); to apply a change, publish it where agents read their config (in checkout mode, run `{BIN} agents edit` in the graph checkout or with `--root` naming it; in ref mode, from any checkout), restart `agents up` (a one-shot `--once` pass keeps the policies it read at start until it ends), then check each agent's `env_mode` and `policy.env.allow` in `agents status --json`, which reads the config from the same place"),
        );
    }
    if !untracked.is_empty() {
        summary.push(format!(
            "a supervisor not confirmed as 0.7.2 or later (an older build, or one that couldn't register) runs {}, whose turns may inherit the launcher's whole environment",
            untracked.join(", ")
        ));
        hints.push("restart `agents up` with this build".to_string());
    }
    if !unreadable.is_empty() {
        summary.push(format!("policy unreadable for {}", unreadable.join(", ")));
        hints.push(format!("`{BIN} agents status` names the problem"));
    }
    if !summary.is_empty() {
        return check("env", Status::Warning, summary.join("; ")).hint(hints.join("; "));
    }
    let sessions = names(&|m| matches!(m, Ok(EnvMode::Session))).len();
    let allowlisted = modes.len() - sessions;
    let mut parts = Vec::new();
    if allowlisted > 0 {
        parts.push(format!(
            "{} on the allowlisted environment",
            plural(allowlisted, "agent")
        ));
    }
    if sessions > 0 {
        parts.push(format!(
            "{} in its own session",
            plural(sessions, "interactive receiver")
        ));
    }
    check("env", Status::Ok, parts.join(", "))
}

/// Whether the agents' instructions are this build's: the mdkg-workflow
/// OpenCode runs a project's plugins without asking, so its file is
/// checked byte for byte.
fn hooks_check(context: &CheckContext<'_>) -> Check {
    let root = context.projection_root;
    let projections = context.projections;
    let enabled: Vec<Harness> = Harness::ALL
        .into_iter()
        .filter(|h| projections.hooks(*h))
        .collect();
    if enabled.is_empty() && !projections.git_hooks() {
        return check("hooks", Status::Skip, "no hook projection is enabled").hint(format!(
            "`{BIN} install --enable hooks:claude,hooks:codex,hooks:opencode` writes them"
        ));
    }
    let mut problems = Vec::new();
    let mut hints = Vec::new();
    let mut sync = Vec::new();
    for &h in &enabled {
        let layout = h.adapter().hook_layout();
        let problem = if let Some(tip) = context.graph_tip {
            // Preserve the exact bytes, including the final newline.
            let canonical = tip_text(
                root,
                tip,
                layout.canonical,
                mdkg_run::install::hook_files::HOOK_FILE_CAP,
            );
            mdkg_run::install::hook_files::status_with_canonical(root, h, canonical.as_deref())
        } else {
            mdkg_run::install::hook_files::status(root, h)
        };
        if let Some(problem) = problem {
            problems.push(problem);
            if let Some(note) = context.preservation_note(layout.target) {
                hints.push(format!(
                    "{note}. Review {} on the graph ref and apply its hooks manually to {}",
                    layout.canonical, layout.target
                ));
            } else {
                sync.push(layout.name);
            }
        }
    }
    let git = projections.git_hooks();
    if git && let Some(p) = mdkg_run::install::hook_files::git_status(root) {
        problems.push(p.summary);
        if let Some(remedy) = p.manual_remedy {
            if p.blocks_targeted_install {
                sync.clear();
            }
            hints.push(remedy);
        } else {
            sync.insert(0, "hooks:git");
        }
    }
    if !sync.is_empty() {
        hints.push(format!("Run `{BIN} install --enable {}`", sync.join(",")));
    }
    // The capability matrix: a rule whose events a harness lacks is named,
    // never silently skipped.
    let matrix: Vec<String> = enabled
        .iter()
        .map(|h| h.name())
        .chain(git.then_some("git"))
        .filter_map(crate::hook::unsupported_line)
        .chain(crate::hook::not_built_line())
        .collect();
    let matrix = if matrix.is_empty() {
        String::new()
    } else {
        format!("; unsupported: {}", matrix.join("; "))
    };
    if problems.is_empty() {
        let names: Vec<String> = enabled
            .iter()
            .map(|h| format!("hooks:{}", h.name()))
            .chain(git.then(|| "hooks:git".to_string()))
            .collect();
        check(
            "hooks",
            Status::Ok,
            format!("{} as their canonical files say{matrix}", names.join(", ")),
        )
    } else {
        check(
            "hooks",
            Status::Warning,
            format!("{}{matrix}", problems.join("; ")),
        )
        .hint(hints.join(". "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_env_check_names_inherited_agents_and_never_values() {
        use mdkg_run::agents::status::EnvMode;
        let row = |name: &str, m: Result<EnvMode, String>| (name.to_string(), m);
        assert_eq!(env_judge(&[], &[]).status, Status::Skip);
        let ok = env_judge(&[row("a", Ok(EnvMode::Allowlist))], &[]);
        assert_eq!(ok.status, Status::Ok);
        assert_eq!(ok.summary, "1 agent on the allowlisted environment");
        let mixed = env_judge(
            &[
                row("a", Ok(EnvMode::Allowlist)),
                row("r", Ok(EnvMode::Session)),
            ],
            &[],
        );
        assert_eq!(mixed.status, Status::Ok);
        assert_eq!(
            mixed.summary,
            "1 agent on the allowlisted environment, 1 interactive receiver in its own session"
        );
        let warned = env_judge(
            &[
                row("a", Ok(EnvMode::Allowlist)),
                row("b", Ok(EnvMode::Inherit)),
                row("c", Ok(EnvMode::Inherit)),
            ],
            &[],
        );
        assert_eq!(warned.status, Status::Warning);
        assert!(warned.summary.ends_with("to b, c"), "{}", warned.summary);
        assert!(
            warned
                .hint
                .unwrap()
                .contains("`policy.env.allow` in `agents status --json`")
        );
        let unreadable = env_judge(&[row("d", Err("policy env: bad".into()))], &[]);
        assert_eq!(unreadable.status, Status::Warning);
        assert!(unreadable.summary.contains('d'));
    }

    #[test]
    fn the_env_check_names_agents_an_older_builds_supervisor_runs() {
        use mdkg_run::agents::status::EnvMode;
        // Allowlisted by the config, but run by a supervisor from before
        // 0.7.2: never counted safe.
        let old = env_judge(
            &[("a".to_string(), Ok(EnvMode::Allowlist))],
            &["a".to_string()],
        );
        assert_eq!(old.status, Status::Warning);
        assert!(
            old.summary.contains("couldn't register) runs a"),
            "{}",
            old.summary
        );
        assert!(old.hint.unwrap().contains("restart `agents up`"));
        // Even with no agent configured or saved here.
        let alone = env_judge(&[], &["x".to_string()]);
        assert_eq!(alone.status, Status::Warning);
    }
}
