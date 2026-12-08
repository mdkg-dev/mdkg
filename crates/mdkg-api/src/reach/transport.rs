//! Transport classification, validation, and POSIX shell quoting for remote
//! `reach` routes.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransportKind {
    /// Known SSH client (or wrapper around one): remote arguments are joined
    /// with spaces and passed to the remote login shell, so every appended
    /// argument must be POSIX single-quoted.
    Ssh,
    /// Direct local `mdkg` executable (or transparent wrapper around it):
    /// receives native argv without a remote shell.
    DirectMdkg,
    /// Unrecognized transport or custom wrapper: fail closed if `root`
    /// contains spaces or shell metacharacters.
    Unknown,
}

/// Validates a remote graph root path before it is stored or passed over a
/// transport: rejects empty/whitespace-only values, control characters
/// (including NUL, CR, LF), single quotes (`'`), and backslashes (`\`, which
/// escape inside single quotes in non-POSIX login shells such as fish).
pub(super) fn validate_remote_root(root: &str) -> Result<(), &'static str> {
    if root.trim().is_empty() {
        return Err("host root must not be empty");
    }
    if root.chars().any(char::is_control) {
        return Err("host root must not contain NUL, newline, or control characters");
    }
    if root.contains('\'') || root.contains('\\') {
        return Err("host root must not contain single quotes or backslashes");
    }
    Ok(())
}

/// Validates both `transport` and `root` together, failing closed on:
/// - invalid `root` characters (control chars, `'`, `\`, empty);
/// - empty or ambiguous/quoted `env -S` transports;
/// - `~` / `~/...` roots on SSH transports (single-quoting disables tilde
///   expansion; require an absolute remote path);
/// - unknown transports paired with a `root` that requires POSIX shell
///   quoting (spaces or shell metacharacters).
pub(super) fn validate_route_inputs(transport: &[String], root: &str) -> Result<(), &'static str> {
    validate_remote_root(root)?;
    match classify_transport(transport)? {
        TransportKind::Ssh => {
            if root == "~" || root.starts_with("~/") {
                return Err("use an absolute remote path instead of ~/... for SSH transports");
            }
            Ok(())
        }
        TransportKind::DirectMdkg => Ok(()),
        TransportKind::Unknown => {
            if mdkg_format::shell::plain_word(root) != root {
                return Err(
                    "unknown transport cannot safely pass a host root containing spaces or shell metacharacters; use an SSH transport or direct mdkg binary",
                );
            }
            Ok(())
        }
    }
}

/// Whether `transport` requires POSIX single-quoting of appended remote args.
pub(super) fn is_ssh_transport(transport: &[String]) -> bool {
    matches!(
        classify_transport(transport),
        Ok(TransportKind::Ssh) | Err(_)
    )
}

/// Quotes one remote argv element as a literal POSIX shell word for SSH
/// transports, through mdkg's single POSIX quoting helper.
pub(super) fn quote_ssh_arg(arg: &str) -> String {
    mdkg_format::shell::quote_posix(arg)
}

fn command_name(word: &str) -> &str {
    Path::new(word)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(word)
}

fn is_env_assignment(word: &str) -> bool {
    matches!(word.split_once('='), Some((k, _)) if !k.is_empty() && !k.starts_with('-'))
}

fn is_unsafe_env_split_string(split: &str) -> bool {
    split.trim().is_empty()
        || split
            .chars()
            .any(|c| c.is_control() || matches!(c, '\'' | '"' | '\\' | '$'))
}

fn splice_env_split<'a>(
    split: &'a str,
    rest: &[&'a str],
    expansions: &mut usize,
) -> Result<Vec<&'a str>, &'static str> {
    if is_unsafe_env_split_string(split) {
        return Err(
            "env -S split string must not be empty or contain quotes, backslashes, `$`, or control characters",
        );
    }
    *expansions += 1;
    if *expansions > 8 {
        return Err("too many nested env -S expansions in transport");
    }
    let mut next: Vec<&'a str> = split.split_ascii_whitespace().collect();
    next.extend_from_slice(rest);
    Ok(next)
}

/// Skips leading flags for a wrapper command where `takes_arg` lists option
/// names that consume the following argv element when not using `=`.
fn skip_wrapper_opts(tokens: &[&str], mut i: usize, takes_arg: &[&str]) -> usize {
    while i < tokens.len() {
        let arg = tokens[i];
        if arg == "--" {
            return i + 1;
        }
        if !arg.starts_with('-') || arg.len() == 1 {
            break;
        }
        if !arg.contains('=') && takes_arg.contains(&arg) {
            i = (i + 2).min(tokens.len());
        } else {
            i += 1;
        }
    }
    i
}

/// Returns the subcommand slice after skipping leading flags for CLI tools
/// like `tailscale`, `tsh`, and `gcloud`.
fn subcommands_after_flags<'a>(tokens: &[&'a str], takes_arg: &[&str]) -> Vec<&'a str> {
    let mut i = 0;
    let mut out = Vec::new();
    while i < tokens.len() {
        let arg = tokens[i];
        if arg == "--" {
            out.extend_from_slice(&tokens[i + 1..]);
            break;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            if !arg.contains('=') && takes_arg.contains(&arg) {
                i = (i + 2).min(tokens.len());
            } else {
                i += 1;
            }
            continue;
        }
        out.push(arg);
        if out.len() >= 3 {
            break;
        }
        i += 1;
    }
    out
}

/// Validates `transport` and unwraps leading transparent command wrappers
/// (`env` including short-option clusters `-iS` and abbreviated `--split*`,
/// `nohup`, `nice`, `timeout`, `stdbuf`, `command`, `exec`, `setsid`, `ionice`,
/// `caffeinate`, `sudo`, `doas`, `torsocks`, `proxychains`/`proxychains4`,
/// `sshpass`, `flatpak-spawn`).
pub(super) fn classify_transport(transport: &[String]) -> Result<TransportKind, &'static str> {
    if transport.first().is_none_or(|p| p.trim().is_empty()) {
        return Err("the transport must name a program");
    }
    let mut tokens: Vec<&str> = transport.iter().map(String::as_str).collect();
    let mut i = 0;
    let mut expansions = 0usize;
    while i < tokens.len() {
        let name = command_name(tokens[i]);
        match name {
            "ssh" | "ssh.exe" | "slogin" | "autossh" | "dbclient" | "plink" | "plink.exe" => {
                return Ok(TransportKind::Ssh);
            }
            "tailscale" | "tailscale.exe" => {
                let subs = subcommands_after_flags(&tokens[i + 1..], &["--socket"]);
                return Ok(if subs.first() == Some(&"ssh") {
                    TransportKind::Ssh
                } else {
                    TransportKind::Unknown
                });
            }
            "tsh" => {
                let subs = subcommands_after_flags(
                    &tokens[i + 1..],
                    &[
                        "-l",
                        "--login",
                        "--proxy",
                        "--user",
                        "--cluster",
                        "-i",
                        "--identity",
                        "--auth",
                        "--jumphost",
                        "-J",
                    ],
                );
                return Ok(if subs.first() == Some(&"ssh") {
                    TransportKind::Ssh
                } else {
                    TransportKind::Unknown
                });
            }
            "gcloud" => {
                let subs = subcommands_after_flags(
                    &tokens[i + 1..],
                    &[
                        "--project",
                        "--account",
                        "--configuration",
                        "--impersonate-service-account",
                        "--verbosity",
                    ],
                );
                let is_ssh = matches!(
                    subs.as_slice(),
                    ["compute", "ssh", ..]
                        | ["alpha", "compute", "ssh", ..]
                        | ["beta", "compute", "ssh", ..]
                );
                return Ok(if is_ssh {
                    TransportKind::Ssh
                } else {
                    TransportKind::Unknown
                });
            }
            "mdkg" | "mdkg.exe" => {
                return Ok(TransportKind::DirectMdkg);
            }
            "env" => {
                i += 1;
                let mut opts = true;
                while i < tokens.len() {
                    let arg = tokens[i];
                    if opts && arg == "--" {
                        opts = false;
                        i += 1;
                        continue;
                    }
                    if opts && arg.starts_with("--") && arg.len() > 2 {
                        let (flag, inline) = arg
                            .split_once('=')
                            .map_or((arg, None), |(f, v)| (f, Some(v)));
                        if flag.len() >= 3 && "--split-string".starts_with(flag) {
                            let (split, rest) = match inline {
                                Some(val) => (val, &tokens[i + 1..]),
                                None => {
                                    let Some(&val) = tokens.get(i + 1) else {
                                        return Err("env -S requires a split-string argument");
                                    };
                                    (val, &tokens[i + 2..])
                                }
                            };
                            tokens = splice_env_split(split, rest, &mut expansions)?;
                            i = 0;
                            continue;
                        }
                        if inline.is_none()
                            && matches!(
                                flag,
                                "--unset"
                                    | "--chdir"
                                    | "--argv0"
                                    | "--block-signal"
                                    | "--ignore-signal"
                                    | "--default-signal"
                            )
                        {
                            i = (i + 2).min(tokens.len());
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    if opts && arg.starts_with('-') && arg.len() > 1 {
                        let mut spliced = false;
                        let mut step = 1usize;
                        for (idx, ch) in arg[1..].char_indices() {
                            if ch == 'S' {
                                let after = &arg[1 + idx + 1..];
                                let (split, rest) = if !after.is_empty() {
                                    (after, &tokens[i + 1..])
                                } else {
                                    let Some(&val) = tokens.get(i + 1) else {
                                        return Err("env -S requires a split-string argument");
                                    };
                                    (val, &tokens[i + 2..])
                                };
                                tokens = splice_env_split(split, rest, &mut expansions)?;
                                i = 0;
                                spliced = true;
                                break;
                            }
                            if matches!(ch, 'u' | 'C' | 'P' | 'a') {
                                if 1 + idx + ch.len_utf8() == arg.len() {
                                    step = 2;
                                }
                                break;
                            }
                        }
                        if !spliced {
                            i = (i + step).min(tokens.len());
                        }
                        continue;
                    }
                    if is_env_assignment(arg) {
                        i += 1;
                        continue;
                    }
                    break;
                }
            }
            "nohup" => {
                i += 1;
                if tokens.get(i) == Some(&"--") {
                    i += 1;
                }
            }
            "nice" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-n", "--adjustment"]);
            }
            "timeout" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-k", "--kill-after", "-s", "--signal"]);
                if i < tokens.len() {
                    i += 1;
                }
            }
            "stdbuf" => {
                i = skip_wrapper_opts(
                    &tokens,
                    i + 1,
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                );
            }
            "command" | "setsid" => {
                i = skip_wrapper_opts(&tokens, i + 1, &[]);
            }
            "exec" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-a"]);
            }
            "ionice" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-c", "-n", "--class", "--classdata"]);
            }
            "caffeinate" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-t", "-w"]);
            }
            "sudo" => {
                i = skip_wrapper_opts(
                    &tokens,
                    i + 1,
                    &[
                        "-u",
                        "--user",
                        "-g",
                        "--group",
                        "-C",
                        "--close-from",
                        "-D",
                        "--chdir",
                        "-h",
                        "--host",
                        "-p",
                        "--prompt",
                        "-r",
                        "--role",
                        "-t",
                        "--type",
                        "-T",
                        "--command-timeout",
                        "-U",
                        "--other-user",
                        "-R",
                        "--chroot",
                    ],
                );
                while i < tokens.len() && is_env_assignment(tokens[i]) {
                    i += 1;
                }
            }
            "doas" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-u", "-C"]);
            }
            "torsocks" => {
                i = skip_wrapper_opts(
                    &tokens,
                    i + 1,
                    &[
                        "-u",
                        "--user",
                        "-p",
                        "--pass",
                        "-a",
                        "--address",
                        "-P",
                        "--port",
                    ],
                );
            }
            "proxychains" | "proxychains4" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-f"]);
            }
            "sshpass" => {
                i = skip_wrapper_opts(&tokens, i + 1, &["-p", "-f", "-d", "-P"]);
            }
            "flatpak-spawn" => {
                i = skip_wrapper_opts(
                    &tokens,
                    i + 1,
                    &[
                        "--directory",
                        "--env",
                        "--forward-fd",
                        "--sandbox-expose",
                        "--sandbox-expose-ro",
                        "--sandbox-expose-path",
                        "--sandbox-expose-path-ro",
                        "--sandbox-a11y-own-name",
                        "--sandbox-flag",
                    ],
                );
            }
            _ => return Ok(TransportKind::Unknown),
        }
    }
    Ok(TransportKind::Unknown)
}
