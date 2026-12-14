//! A failed command-line parse in words: the message, the command it was
//! for and the help page to point at, never quoting what was typed.

use std::ffi::OsString;

use clap::CommandFactory;

use crate::{Cli, schema};

/// Whether `s` looks like a flag (`-x`, `--name-2`), not typed text that
/// happens to start with a dash.
fn flag_token(s: &str) -> bool {
    let name = s.strip_prefix("--").or_else(|| s.strip_prefix('-'));
    name.is_some_and(|n| {
        n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

/// A parse error in words, naming the argument but never quoting a value
/// that was typed: free-text values may contain secrets.
pub(crate) fn usage_message(e: &clap::Error) -> String {
    use clap::error::{ContextKind, ContextValue, ErrorKind as Kind};
    let named = |kind| match e.get(kind) {
        Some(ContextValue::String(s)) => Some(s.clone()),
        Some(ContextValue::Strings(v)) => Some(v.join(", ")),
        _ => None,
    };
    let (what, arg) = match e.kind() {
        Kind::InvalidValue | Kind::ValueValidation => {
            let empty = matches!(
                e.get(ContextKind::InvalidValue),
                Some(ContextValue::String(v)) if v.is_empty()
            ) || e.get(ContextKind::InvalidValue).is_none();
            let what = if empty {
                "missing value for"
            } else {
                "invalid value for"
            };
            (what, named(ContextKind::InvalidArg))
        }
        // A typed flag is named, without anything after `=`; a stray
        // positional is typed text, so it isn't quoted.
        // What was typed is never echoed: a flag-looking word can be a
        // secret too. Clap's suggestion is a real flag, so it's named.
        Kind::UnknownArgument => match named(ContextKind::SuggestedArg) {
            Some(s) => ("unknown argument; did you mean", Some(s)),
            None if named(ContextKind::InvalidArg).is_some_and(|a| flag_token(&a)) => {
                ("unknown argument", None)
            }
            None => ("unexpected extra argument", None),
        },
        Kind::MissingRequiredArgument => {
            ("missing required argument", named(ContextKind::InvalidArg))
        }
        Kind::InvalidSubcommand => ("unknown command", None),
        Kind::MissingSubcommand | Kind::DisplayHelpOnMissingArgumentOrSubcommand => {
            ("missing command", None)
        }
        Kind::ArgumentConflict => {
            let arg = named(ContextKind::InvalidArg);
            let prior = named(ContextKind::PriorArg);
            if arg.is_some() && arg == prior {
                ("given more than once:", arg)
            } else {
                // Clap supplies declared argument names here, including
                // value placeholders, never the values that were typed.
                let args = match (arg, prior) {
                    (Some(a), Some(b)) => Some(format!("{a} with {b}")),
                    (a, b) => a.or(b),
                };
                ("conflicting arguments", args)
            }
        }
        Kind::TooManyValues | Kind::TooFewValues | Kind::WrongNumberOfValues => {
            ("wrong number of values for", named(ContextKind::InvalidArg))
        }
        _ => ("invalid arguments", None),
    };
    let message = match arg {
        Some(a) => format!("{what} {a}"),
        None => what.to_string(),
    };
    // A flag's allowed values are its own, not what was typed.
    match (e.kind(), named(ContextKind::ValidValue)) {
        (Kind::InvalidValue, Some(valid)) if !valid.is_empty() => {
            format!("{message}; expected one of: {valid}")
        }
        _ => message,
    }
}

/// The command a failed parse names, as typed words that are real
/// commands (`claim`, `msg send`), for its help hint; empty for none.
pub(crate) fn help_target(args: &[OsString]) -> String {
    let mut cmd = Cli::command();
    let mut words: Vec<String> = Vec::new();
    let mut rest = args.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(w) = rest.next() {
        match w {
            // After `--` every word is a value, never a command, even
            // where a global flag would take it as its own.
            "--root" | "-r" | "--as" => {
                if rest.next() == Some("--") {
                    break;
                }
            }
            "--" => break,
            w if w.starts_with('-') => {}
            w => match cmd.find_subcommand(w) {
                Some(sub) => {
                    words.push(sub.get_name().to_string());
                    cmd = sub.clone();
                }
                None => break,
            },
        }
    }
    words.join(" ")
}

/// The command a failed parse was for, as its schema names it: the first
/// word that isn't a global flag or its value.
pub(crate) fn command_named(args: &[OsString]) -> &'static str {
    let mut words = Vec::new();
    let mut rest = args.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(w) = rest.next() {
        match w {
            "--root" | "-r" | "--as" => {
                rest.next();
            }
            w if w.starts_with('-') => {}
            w => words.push(w),
        }
        if words.len() == 2 {
            break;
        }
    }
    // `msg send`, `store restore` and the like have a schema per
    // subcommand: any group schema::COMMANDS names as `<group>.<sub>`.
    let grouped = |w: &str| {
        schema::COMMANDS
            .iter()
            .any(|c| c.strip_prefix(w).is_some_and(|r| r.starts_with('.')))
    };
    match (words.first().copied(), words.get(1).copied()) {
        (Some(w), Some(sub)) if grouped(w) => schema::COMMANDS
            .iter()
            .copied()
            .find(|c| c.strip_prefix(w).and_then(|r| r.strip_prefix('.')) == Some(sub))
            .unwrap_or("cli"),
        (Some(w), _) => schema::COMMANDS
            .iter()
            .copied()
            .find(|c| *c == w)
            .unwrap_or("cli"),
        (None, _) => "cli",
    }
}
