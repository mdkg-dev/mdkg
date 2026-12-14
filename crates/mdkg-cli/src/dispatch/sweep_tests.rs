use super::{reports, strict_preview_or_read, sweeps};
use crate::Cli;
use clap::{CommandFactory, FromArgMatches};
use std::collections::BTreeSet;

#[test]
fn only_writers_sweep_and_every_preview_flag_has_a_parsed_case() {
    let mut tree = Cli::command();
    let mut covered = BTreeSet::new();
    for line in [
        "batch --data-file - --dry",
        "work localize --dry-run",
        "skills sync --dry-run",
        "config set key value --dry-run",
        "config unset key --dry-run",
        "agents up worker --once --dry-run",
        "init --dry-run",
        "install --dry-run",
        "migrate --dry-run",
        "main wave test --base a --head b --dry-run",
        "graph migrate-ref --dry-run",
        "handover --to reader --notes here --dry-run summaries",
        "graph remote approve --dry-run",
        "lease stats",
        "doctor",
        "context render --check",
        "format",
        "list",
        "--read-only list",
        "format --write",
        "new task example",
    ] {
        let args = std::iter::once("mdkg").chain(line.split_whitespace());
        let matches = tree
            .try_get_matches_from_mut(args)
            .unwrap_or_else(|e| panic!("{line}: {e}"));
        let cli = Cli::from_arg_matches(&matches).unwrap();
        let cmd = &cli.command;
        let writer = matches!(line, "format --write" | "new task example");
        assert_eq!(
            sweeps(
                cmd,
                cli.read_only || strict_preview_or_read(cmd),
                reports(cmd, &matches)
            ),
            writer,
            "{line}"
        );
        assert!(!sweeps(cmd, true, false));
        assert!(!sweeps(cmd, false, true));
        let mut path = Vec::new();
        let mut args = &matches;
        while let Some((sub, next)) = args.subcommand() {
            path.push(sub);
            args = next;
        }
        for flag in ["dry-run", "dry", "preview"] {
            if line
                .split_whitespace()
                .any(|s| s.strip_prefix("--") == Some(flag))
            {
                assert!(!writer);
                covered.insert((path.join(" "), flag));
            }
        }
    }

    fn check(cmd: &clap::Command, path: &str, covered: &BTreeSet<(String, &str)>) {
        for arg in cmd.get_arguments() {
            if let Some(flag @ ("dry-run" | "dry" | "preview")) = arg.get_long() {
                assert!(
                    covered.contains(&(path.to_owned(), flag)),
                    "missing {path} --{flag}"
                );
            }
        }
        for sub in cmd.get_subcommands() {
            check(sub, format!("{path} {}", sub.get_name()).trim(), covered);
        }
    }
    check(&tree, "", &covered);
}
