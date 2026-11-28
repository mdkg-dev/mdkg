//! A fake harness for tests: a stand-in for Claude Code, Codex or OpenCode
//! that plays a scripted turn from a fixture file. New tests use it
//! instead of the shell fakes under `crates/mdkg-run/tests/fixtures`.
//!
//! The binary (`mdkg-fake-harness`) reads its [`Script`] from the file
//! `$MDKG_FAKE_HARNESS_SCRIPT` names, else `fake-harness.json` in its
//! working folder, so a launcher can start it with any argv. It plays the
//! first [`Run`] whose `when` its argv starts with: reads stdin to its end,
//! appends a [`Record`] of the invocation when the script asks for one,
//! then plays the run's [`Step`]s in order. A run that ends without an
//! `exit` step exits 0.
//!
//! A record never holds a credential or a raw machine path: it keeps only
//! the environment names an allowlist admits ([`RECORDED_ENV`], or the
//! script's `record_env`), never a credential-shaped one
//! ([`credential_shaped`]), and writes every path it knows as a
//! placeholder ([`Redaction`]).
//!
//! The library holds the script types, so a test can build a script in
//! Rust and write it as JSON ([`Script::write`]), and [`play`], which the
//! binary calls. Its only mdkg crate is `mdkg-session`, for the harness
//! ids ([`Harness`]): it depends on no launcher.
//!
//! A script's text may name parts of the invocation, filled in as it
//! plays: `${after:--session-id|--resume}` is the argument after the first
//! of those flags in argv (empty when none is there), and `${cwd}` the
//! working folder.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use mdkg_session::Harness;
use serde::{Deserialize, Serialize};

/// The variable naming the script file.
pub const SCRIPT_ENV: &str = "MDKG_FAKE_HARNESS_SCRIPT";
/// The script file in the working folder, when the variable is unset.
pub const SCRIPT_FILE: &str = "fake-harness.json";
/// The exit code when the fake itself fails (no script, an invalid one, no
/// run for its argv, an unwritable record), with the reason on stderr.
pub const FAKE_FAILED: i32 = 97;

/// What one fake harness does, for every argv it may be started with.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// A file (relative to the working folder) each invocation appends its
    /// [`Record`] to, one JSON line each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// The environment names a record keeps, in place of [`RECORDED_ENV`]
    /// (a final `*` is a prefix). A credential-shaped name is dropped
    /// whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_env: Option<Vec<String>>,
    /// The runs, by argv: the first whose `when` matches plays.
    pub runs: Vec<Run>,
}

/// One invocation's behavior.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// The arguments argv must start with (after the program name); empty
    /// matches any argv.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<String>,
    /// Whether it reads stdin to its end before the steps, as a harness
    /// reads its prompt. A run whose caller keeps stdin open sets false.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub read_stdin: bool,
    pub steps: Vec<Step>,
}

/// One thing a run does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Prints one line on stdout.
    Stdout(String),
    /// Prints one line on stderr.
    Stderr(String),
    /// Prints the harness's usage-limit message, in its own shape.
    UsageLimit(UsageLimit),
    /// Writes a file, relative to the working folder, as an agent's edit.
    WriteFile { path: String, text: String },
    /// Exits with this code.
    Exit(i32),
    /// Dies by SIGABRT, a crash with no exit code.
    Abort,
    /// Blocks until it is killed, as a turn that never ends.
    Hang,
}

/// A usage-limit message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageLimit {
    pub harness: Harness,
    /// Claude's `rateLimitType`: `seven_day` (the default) or `five_hour`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// Claude's `resetsAt`, epoch seconds (default 1793000000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// What an invocation was started with, as a record line holds it: its
/// argv, the allowlisted environment and stdin, each path in them written
/// as a placeholder ([`Redaction`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: String,
}

/// The environment names a record keeps by default (a final `*` is a
/// prefix): mdkg's own `MDKG_*`, and where each harness keeps its config
/// (Claude Code's `CLAUDE_CONFIG_DIR`, Codex's `CODEX_HOME`, OpenCode's
/// `OPENCODE_*`), plus `HOME` and `TMPDIR`, whose values are placeholders.
/// Every other name is dropped.
pub const RECORDED_ENV: &[&str] = &[
    "MDKG_*",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "OPENCODE_*",
    "HOME",
    "TMPDIR",
];

/// The parts of a name that mark it as a credential's, whatever allowlist
/// admits it.
const CREDENTIAL_WORDS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASS",
    "CREDENTIAL",
    "AUTH",
    "COOKIE",
    "SESSION",
    "PRIVATE",
];

/// Whether `name` looks like a credential's variable (`OPENCODE_API_KEY`,
/// `MDKG_TOKEN`, `GH_PASSWORD`): a record never keeps one.
pub fn credential_shaped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    CREDENTIAL_WORDS.iter().any(|w| upper.contains(w))
}

/// Whether `allow` (names, a final `*` a prefix) admits `name`.
fn admitted(allow: &[String], name: &str) -> bool {
    allow.iter().any(|a| match a.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => a == name,
    })
}

/// The part of `env` a record keeps: the names `allow` admits (a final
/// `*` is a prefix), less every credential-shaped one, in name order.
pub fn recorded_env(env: &[(String, String)], allow: &[String]) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = env
        .iter()
        .filter(|(k, _)| admitted(allow, k) && !credential_shaped(k))
        .cloned()
        .collect();
    kept.sort();
    kept
}

/// Writes machine paths as placeholders: the working folder as `${cwd}`,
/// `$HOME` as `${home}` and `$TMPDIR` as `${tmp}`, each as given and as
/// it resolves (macOS's `/var` is `/private/var`), longest first so a
/// folder inside another gets its own name.
#[derive(Debug, Clone, Default)]
pub struct Redaction {
    pairs: Vec<(String, &'static str)>,
}

impl Redaction {
    /// The redaction for an invocation's working folder and environment.
    pub fn for_invocation(inv: &Invocation) -> Self {
        let var = |name: &str| {
            inv.env
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| PathBuf::from(v))
        };
        let mut r = Self::default();
        r.add(&inv.cwd, "${cwd}");
        if let Some(home) = var("HOME") {
            r.add(&home, "${home}");
        }
        if let Some(tmp) = var("TMPDIR") {
            r.add(&tmp, "${tmp}");
        }
        r
    }

    /// Writes `path` as `placeholder`, in each spelling it may take: as
    /// given, as it resolves, and without macOS's `/private` (its `/var`
    /// and `/tmp` are links into it, so a launcher may name either). The
    /// root and an empty path are never replaced.
    pub fn add(&mut self, path: &Path, placeholder: &'static str) {
        let resolved = path.canonicalize().ok();
        for p in std::iter::once(path).chain(resolved.as_deref()) {
            let text = p.to_string_lossy();
            let text = text.trim_end_matches('/');
            let short = text.strip_prefix("/private").filter(|t| t.starts_with('/'));
            for t in std::iter::once(text).chain(short) {
                if !t.is_empty() && !self.pairs.iter().any(|(v, _)| v == t) {
                    self.pairs.push((t.to_owned(), placeholder));
                }
            }
        }
        self.pairs.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
    }

    /// `text` with each known path written as its placeholder.
    pub fn apply(&self, text: &str) -> String {
        self.pairs
            .iter()
            .fold(text.to_owned(), |t, (v, p)| t.replace(v.as_str(), p))
    }

    /// The record of `inv` with `stdin`: the environment `allow` admits,
    /// and every path redacted.
    pub fn record(&self, inv: &Invocation, allow: &[String], stdin: &str) -> Record {
        Record {
            argv: inv.argv.iter().map(|a| self.apply(a)).collect(),
            env: recorded_env(&inv.env, allow)
                .into_iter()
                .map(|(k, v)| (k, self.apply(&v)))
                .collect(),
            stdin: self.apply(stdin),
        }
    }
}

/// How a played run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exit(i32),
    Abort,
    Hang,
}

/// The invocation a run plays for.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// The arguments, without the program name.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

impl Script {
    /// A script with one run, for any argv.
    pub fn steps(steps: Vec<Step>) -> Self {
        Self {
            record: None,
            record_env: None,
            runs: vec![Run {
                when: Vec::new(),
                read_stdin: true,
                steps,
            }],
        }
    }

    /// Writes the script as JSON to `path`.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let text = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        std::fs::write(path, text)
    }

    /// Reads the script at `path`.
    pub fn read(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
        serde_json::from_slice(&text).map_err(|e| format!("{} is no script: {e}", path.display()))
    }

    /// The run for `argv`: the first whose `when` it starts with.
    pub fn run_for(&self, argv: &[String]) -> Option<&Run> {
        self.runs.iter().find(|r| argv.starts_with(&r.when))
    }
}

/// The script file for an invocation: `$MDKG_FAKE_HARNESS_SCRIPT`, else
/// `fake-harness.json` in `cwd`.
pub fn script_path(inv: &Invocation) -> PathBuf {
    match inv.env.iter().find(|(k, _)| k == SCRIPT_ENV) {
        Some((_, v)) if !v.is_empty() => inv.cwd.join(v),
        _ => inv.cwd.join(SCRIPT_FILE),
    }
}

/// Plays `script`'s run for `inv`: reads `stdin` (unless the run says
/// not), appends the record, and writes each step's output, flushed line
/// by line. Says how the run ends, for the caller to carry out; an `Err`
/// is the fake's own failure.
pub fn play(
    script: &Script,
    inv: &Invocation,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<End, String> {
    let run = script
        .run_for(&inv.argv)
        .ok_or_else(|| format!("no run in the script for argv {:?}", inv.argv))?;
    let mut input = String::new();
    if run.read_stdin {
        stdin
            .read_to_string(&mut input)
            .map_err(|e| format!("can't read stdin: {e}"))?;
    }
    if let Some(file) = &script.record {
        let allow: Vec<String> = match &script.record_env {
            Some(names) => names.clone(),
            None => RECORDED_ENV.iter().map(|n| n.to_string()).collect(),
        };
        let record = Redaction::for_invocation(inv).record(inv, &allow, &input);
        append_record(&inv.cwd.join(file), &record)?;
    }
    let io = |e: io::Error| format!("can't write output: {e}");
    for step in &run.steps {
        match step {
            Step::Stdout(text) => line(out, &expand(text, inv)).map_err(io)?,
            Step::Stderr(text) => line(err, &expand(text, inv)).map_err(io)?,
            Step::UsageLimit(limit) => {
                let (to_out, text) = limit_message(limit, inv);
                line(if to_out { &mut *out } else { &mut *err }, &text).map_err(io)?;
            }
            Step::WriteFile { path, text } => {
                let path = inv.cwd.join(path);
                std::fs::write(&path, expand(text, inv))
                    .map_err(|e| format!("can't write {}: {e}", path.display()))?;
            }
            Step::Exit(code) => return Ok(End::Exit(*code)),
            Step::Abort => return Ok(End::Abort),
            Step::Hang => return Ok(End::Hang),
        }
    }
    Ok(End::Exit(0))
}

fn line(w: &mut dyn Write, text: &str) -> io::Result<()> {
    writeln!(w, "{text}")?;
    w.flush()
}

fn append_record(path: &Path, record: &Record) -> Result<(), String> {
    let mut text = serde_json::to_string(record).map_err(|e| e.to_string())?;
    text.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("can't record to {}: {e}", path.display()))
}

/// The usage-limit message for `limit`: whether it goes on stdout, and
/// its line. Claude's is its current shape, a rejected `rate_limit_event`
/// then a 429 result; Codex's its `ERROR:` line on stderr; OpenCode's its
/// error event.
fn limit_message(limit: &UsageLimit, inv: &Invocation) -> (bool, String) {
    match limit.harness {
        Harness::Claude => {
            let session = after(&inv.argv, &["--session-id", "--resume"]);
            let window = limit.window.as_deref().unwrap_or("seven_day");
            let wording = match window {
                "five_hour" => "You've hit your 5-hour limit \u{b7} resets 3pm",
                _ => "You've hit your weekly limit \u{b7} resets 3pm",
            };
            let event = serde_json::json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "rejected",
                    "resetsAt": limit.resets_at.unwrap_or(1_793_000_000),
                    "rateLimitType": window,
                },
                "session_id": session,
            });
            let result = serde_json::json!({
                "type": "result",
                "subtype": "success",
                "is_error": true,
                "api_error_status": 429,
                "result": wording,
                "session_id": session,
            });
            (true, format!("{event}\n{result}"))
        }
        Harness::Codex => (
            false,
            "ERROR: You've hit your usage limit. Try again later.".into(),
        ),
        Harness::OpenCode => (
            true,
            serde_json::json!({
                "type": "error",
                "error": {"name": "APIError", "data": {"message": "usage_limit_reached"}},
            })
            .to_string(),
        ),
    }
}

/// The argument after the first of `flags` in `argv`, else empty.
fn after<'a>(argv: &'a [String], flags: &[&str]) -> &'a str {
    argv.windows(2)
        .find(|w| flags.contains(&w[0].as_str()))
        .map_or("", |w| w[1].as_str())
}

/// `text` with each `${after:FLAG|FLAG}` and `${cwd}` filled in; any
/// other `${…}` is left as it is.
fn expand(text: &str, inv: &Invocation) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &tail[..end];
        if name == "cwd" {
            out.push_str(&inv.cwd.to_string_lossy());
        } else if let Some(flags) = name.strip_prefix("after:") {
            let flags: Vec<&str> = flags.split('|').collect();
            out.push_str(after(&inv.argv, &flags));
        } else {
            out.push_str(&rest[start..start + 2 + end + 1]);
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inv(argv: &[&str]) -> Invocation {
        Invocation {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: PathBuf::from("/w"),
            env: Vec::new(),
        }
    }

    #[test]
    fn expand_fills_the_flag_value_and_cwd_and_keeps_the_rest() {
        let i = inv(&["-p", "--resume", "s1"]);
        assert_eq!(
            expand("a ${after:--session-id|--resume} ${cwd} ${x} $y ${", &i),
            "a s1 /w ${x} $y ${"
        );
        assert_eq!(expand("[${after:--nope}]", &i), "[]");
    }

    #[test]
    fn a_record_keeps_only_allowlisted_names_never_a_credential_shaped_one() {
        let env: Vec<(String, String)> = [
            ("PATH", "/bin"),
            ("SECRET_TOKEN", "x"),
            (SCRIPT_ENV, "lane"),
            ("MDKG_API_TOKEN", "x"),
            ("OPENCODE_CONFIG_CONTENT", "{}"),
            ("OPENCODE_API_KEY", "x"),
            ("CODEX_HOME", "/h/.codex"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let allow: Vec<String> = RECORDED_ENV.iter().map(|n| n.to_string()).collect();
        let names: Vec<String> = recorded_env(&env, &allow)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(names, ["CODEX_HOME", SCRIPT_ENV, "OPENCODE_CONFIG_CONTENT"]);
        // A script's own list replaces the default, and still drops a
        // credential's name.
        let own = vec!["PATH".to_string(), "SECRET_TOKEN".to_string()];
        assert_eq!(recorded_env(&env, &own), [("PATH".into(), "/bin".into())]);
    }

    #[test]
    fn redaction_writes_the_innermost_known_path_as_its_placeholder() {
        let i = Invocation {
            argv: vec!["--add-dir".into(), "/t/run/work/sub".into()],
            cwd: PathBuf::from("/t/run/work"),
            env: vec![
                ("HOME".into(), "/t".into()),
                ("TMPDIR".into(), "/t/run/".into()),
                ("CODEX_HOME".into(), "/t/.codex".into()),
            ],
        };
        let allow = vec!["CODEX_HOME".to_string()];
        let r = Redaction::for_invocation(&i).record(&i, &allow, "in /t/run/work and /t/run/x");
        assert_eq!(r.argv, ["--add-dir", "${cwd}/sub"]);
        assert_eq!(r.env, [("CODEX_HOME".into(), "${home}/.codex".into())]);
        assert_eq!(r.stdin, "in ${cwd} and ${tmp}/x");
        // The root is never a placeholder.
        let mut root = Redaction::default();
        root.add(Path::new("/"), "${home}");
        assert_eq!(root.apply("/a/b"), "/a/b");
    }

    #[test]
    fn the_first_matching_run_plays() {
        let mut s = Script::steps(vec![Step::Exit(1)]);
        s.runs.insert(
            0,
            Run {
                when: vec!["auth".into()],
                read_stdin: false,
                steps: vec![Step::Exit(2)],
            },
        );
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let end = |argv: &[&str], o: &mut Vec<u8>, e: &mut Vec<u8>| {
            play(&s, &inv(argv), &mut io::empty(), o, e).expect("plays")
        };
        assert_eq!(end(&["auth", "status"], &mut o, &mut e), End::Exit(2));
        assert_eq!(end(&["-p"], &mut o, &mut e), End::Exit(1));
    }

    #[test]
    fn a_script_round_trips_through_json() {
        let s = Script {
            record: Some("rec.jsonl".into()),
            record_env: Some(vec!["MDKG_*".into()]),
            runs: vec![Run {
                when: vec!["--version".into()],
                read_stdin: false,
                steps: vec![
                    Step::Stdout("x".into()),
                    Step::UsageLimit(UsageLimit {
                        harness: Harness::OpenCode,
                        window: None,
                        resets_at: None,
                    }),
                    Step::Hang,
                ],
            }],
        };
        let text = serde_json::to_string(&s).expect("json");
        assert!(
            text.contains(r#""hang""#) && text.contains(r#""opencode""#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Script>(&text).expect("back"), s);
    }
}
