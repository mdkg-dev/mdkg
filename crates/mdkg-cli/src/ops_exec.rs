//! What the interfaces share about the CLI's operations: the request
//! arguments derived from each command's clap definition, and serve's
//! admission of a request (`served`). Every served operation runs in this
//! process through the registry's one dispatcher (`crate::dispatch`);
//! no operation runs as a CLI subprocess.

use std::path::PathBuf;

pub(crate) mod served;

/// This process's own executable, never one found on PATH or through a
/// symlink: serve watches it to drain once its program is replaced. On
/// Linux that's `/proc/self/exe`; elsewhere the canonical path of
/// `current_exe()`.
pub(crate) fn self_exe() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let exe = PathBuf::from("/proc/self/exe");
        if exe.exists() {
            return Ok(exe);
        }
    }
    std::fs::canonicalize(std::env::current_exe()?)
}

/// Writes a test's stand-in program (`#!/bin/sh` and `body`) at `path`,
/// executable, and runs it once to the end before any test times it.
///
/// The first run of a newly written program can be held for seconds
/// before its first instruction (macOS checks it at exec; measured under a
/// full check: median 158 ms, one in ten over 3.7 s, worst 154 s, while a
/// second run took at most 42 ms). A test whose deadline starts at the
/// spawn would time that check, not the program. The warm-up run exits
/// before `body` (`MDKG_TEST_WARM` is set only for it), so it has no
/// effects.
#[cfg(test)]
pub(crate) fn test_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    std::fs::write(
        path,
        format!("#!/bin/sh\n[ \"${{MDKG_TEST_WARM:-}}\" = 1 ] && exit 0\n{body}\n"),
    )
    .expect("write the stand-in");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make the stand-in executable");
    let warm = Command::new(path)
        .env("MDKG_TEST_WARM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run the stand-in once");
    assert!(warm.success(), "the stand-in's warm-up run failed: {warm}");
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use crate::registry::ops;
    use mdkg_ops::registry::{NOT_OPS, not_an_op};

    /// Every CLI command by its words, and whether it takes `--json`.
    fn commands() -> Vec<(Vec<String>, bool)> {
        fn walk(c: &clap::Command, words: &mut Vec<String>, out: &mut Vec<(Vec<String>, bool)>) {
            out.push((
                words.clone(),
                c.get_arguments().any(|a| a.get_id() == "json"),
            ));
            for sub in c.get_subcommands() {
                words.push(sub.get_name().to_string());
                walk(sub, words, out);
                words.pop();
            }
        }
        let mut out = Vec::new();
        walk(&crate::Cli::command(), &mut Vec::new(), &mut out);
        out
    }

    fn named(words: &[String], cli: &[&str]) -> bool {
        words.iter().map(String::as_str).eq(cli.iter().copied())
    }

    #[test]
    fn every_json_command_is_an_operation_or_says_why_not() {
        let commands = commands();
        let mut unlisted = Vec::new();
        for (words, _) in commands.iter().filter(|(_, json)| *json) {
            let w: Vec<&str> = words.iter().map(String::as_str).collect();
            // A row a flag value picks (`agents events --follow`, `doctor
            // --only store`) is another operation of the same command, or
            // that command with that value only: the command itself is
            // still an operation or excluded on its own.
            let rows = ops()
                .iter()
                .filter(|op| op.cli == w.as_slice() && op.when.is_none())
                .count();
            match (rows, not_an_op(&w)) {
                (1, None) | (0, Some(_)) => {}
                (n, why) => unlisted.push(format!("{w:?}: {n} operations, excluded: {why:?}")),
            }
        }
        assert_eq!(unlisted, Vec::<String>::new());
        // Nothing listed is stale: each operation is a `--json` command,
        // and each exclusion names a command.
        for op in ops() {
            assert!(
                commands
                    .iter()
                    .any(|(words, json)| *json && named(words, op.cli)),
                "{} names no --json command",
                op.name
            );
        }
        for not in NOT_OPS {
            assert!(
                commands.iter().any(|(words, _)| named(words, not.cli)),
                "{:?} names no command",
                not.cli
            );
        }
    }
}
