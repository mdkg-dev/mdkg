//! `xtask pins`: the GitHub workflows pin every action by commit SHA,
//! and install cargo-dist at a fixed version by `cargo install --locked`
//! (crates.io's checksums) instead of a downloaded installer piped to a
//! shell.
//!
//! `dist generate` rewrites .github/workflows/release.yml with tag-pinned
//! actions and a `curl | sh` install, so run `xtask pins` after it.
//!
//! - `pins`: rewrite the workflows to [`PINS`].
//! - `pins --check`: fail if any workflow uses an unpinned action or
//!   installs dist any other way (offline).
//! - `pins --resolve`: look each pin's tag up with `git ls-remote`
//!   (network, read only) and print the table, so a maintainer can review a
//!   new tag's commit before pinning it.

use std::collections::BTreeSet;
use std::path::Path;

/// The workflows checked: release workflows publish (some with tokens);
/// CI also runs repository code.
pub const WORKFLOWS: [&str; 4] = [
    ".github/workflows/release.yml",
    ".github/workflows/pypi.yml",
    ".github/workflows/publish.yml",
    ".github/workflows/ci.yml",
];

/// The cargo-dist release the workflows install.
pub const DIST_VERSION: &str = "0.32.0";

/// The one accepted dist install: crates.io's checksums, never a
/// downloaded installer.
pub const DIST_INSTALL: &str = "cargo install cargo-dist --version 0.32.0 --locked";

/// `action@tag` and the commit that tag named when it was pinned, looked
/// up 2026-10-25 with `--resolve` (the peeled commit for an annotated
/// tag). The one table: generated workflows (private CI) take their pins
/// from here through [`pinned`], never from a copy.
pub const PINS: &[(&str, &str)] = &[
    (
        "actions/attest@v4",
        "1e69f48acb82d1966a394da916b4c1698aa569d6",
    ),
    (
        "actions/checkout@v4",
        "11d5960a326750d5838078e36cf38b85af677262",
    ),
    (
        "actions/checkout@v6",
        "d23441a48e516b6c34aea4fa41551a30e30af803",
    ),
    (
        "actions/download-artifact@v4",
        "d3f86a106a0bac45b974a628896c90dbdf5c8093",
    ),
    (
        "actions/download-artifact@v8",
        "9000827ccba6bdab643e8b6fd33ac0654aef8333",
    ),
    // v4 and v2 tag commits verified 2026-10-27 on upstream release pages,
    // with a matching read-only --resolve receipt from the orchestrator:
    // https://github.com/actions/setup-node/releases/tag/v4
    // https://github.com/Swatinem/rust-cache/releases/tag/v2
    (
        "actions/setup-node@v4",
        "49933ea5288caeca8642d1e84afbd3f7d6820020",
    ),
    (
        "actions/setup-node@v6",
        "249970729cb0ef3589644e2896645e5dc5ba9c38",
    ),
    (
        "Swatinem/rust-cache@v2",
        "d1527c8f67ef9af357290475d4af4b0fab8f12e0",
    ),
    (
        "actions/upload-artifact@v4",
        "ea165f8d65b6e75b540449e92b4886f43607fa02",
    ),
    (
        "actions/upload-artifact@v7",
        "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
    ),
    (
        "PyO3/maturin-action@v1",
        "e83996d129638aa358a18fbd1dfb82f0b0fb5d3b",
    ),
    // pypa's own advice is a full version tag pinned by commit, not its
    // moving `release/v1` branch.
    (
        "pypa/gh-action-pypi-publish@v1.13.0",
        "ed0c53931b1dc9bd32cbe73a98c7f6766f8a527e",
    ),
    // A lightweight tag; resolved by the orchestrator 2026-10-29. v1.0.6
    // (2026-10-21) changes the bundled code and waits for its own review.
    (
        "rust-lang/crates-io-auth-action@v1.0.5",
        "c6f97d42243bad5fab37ca0427f495c86d5b1a18",
    ),
];

/// Moving refs, replaced by a pinned tag of the same line.
pub const RETAG: &[(&str, &str)] = &[(
    "pypa/gh-action-pypi-publish@release/v1",
    "pypa/gh-action-pypi-publish@v1.13.0",
)];

/// The commit pinned for `action@tag`, if any.
pub fn pin(key: &str) -> Option<&'static str> {
    PINS.iter().find(|(k, _)| *k == key).map(|(_, sha)| *sha)
}

/// The `uses:` value for `action@tag` as the check accepts it
/// (`actions/checkout@<sha> # v4`), so a generated workflow writes its
/// pins from [`PINS`].
pub fn pinned(key: &str) -> Option<String> {
    let (action, tag) = key.split_once('@')?;
    pin(key).map(|sha| format!("{action}@{sha} # {tag}"))
}

fn retag(key: &str) -> &str {
    RETAG
        .iter()
        .find(|(from, _)| *from == key)
        .map_or(key, |(_, to)| *to)
}

/// Checks the four workflows: every problem goes to stderr, and the
/// error names the command that rewrites them.
pub fn check(root: &Path) -> Result<(), String> {
    let mut problems = Vec::new();
    for name in WORKFLOWS {
        let text = std::fs::read_to_string(root.join(name)).map_err(|e| format!("{name}: {e}"))?;
        problems.extend(check_text(name, &text));
    }
    for p in &problems {
        eprintln!("{p}");
    }
    if !problems.is_empty() {
        return Err(
            "run `cargo run --quiet --locked -p mdkg-xtask -- pins` (after `dist generate`)".into(),
        );
    }
    println!("workflows pinned ({} files)", WORKFLOWS.len());
    Ok(())
}

/// The problems in one workflow's text, each `<name>:<line>: …`; none
/// means pinned. Fails closed: every `uses:` must be a local action, a
/// Docker image by digest, or a pinned commit with its tag; every dist
/// install the pinned command.
pub fn check_text(name: &str, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let lines = splitlines(text, false);
    for (i, line) in lines.iter().enumerate() {
        let where_ = format!("{name}:{}", i + 1);
        let uses = uses_any(line);
        if uses.is_none() && any_uses_key(line) && !lstrip(line).starts_with('#') {
            problems.push(format!(
                "{where_}: a `uses` this check can't read; write it as `- uses: <action>`"
            ));
        }
        if let Some((_, raw)) = uses {
            let (value, tag) = uses_value(raw);
            if let Some(problem) = value_problem(&value, tag.as_deref()) {
                problems.push(format!("{where_}: {problem}"));
            }
        }
        if line.contains("cargo-dist-installer") || line.contains("install_dist") {
            problems.push(format!(
                "{where_}: installs dist another way than `{DIST_INSTALL}`"
            ));
        }
        if cargo_dist(line) && strip(line) != format!("run: {DIST_INSTALL}") {
            problems.push(format!(
                "{where_}: installs dist without exactly `{DIST_INSTALL}`"
            ));
        }
        if let Some(column) = dist_step(line)
            && step_runs(&lines[i + 1..], column) != [format!("run: {DIST_INSTALL}")]
        {
            problems.push(format!(
                "{where_}: this step must run exactly `{DIST_INSTALL}`"
            ));
        }
    }
    problems
}

/// Why a `uses:` value isn't pinned, if it isn't.
fn value_problem(value: &str, tag: Option<&str>) -> Option<String> {
    if value.starts_with("./") || is_digest(value) {
        return None;
    }
    let Some((action, reference)) = split_ref(value) else {
        return Some(format!("{} isn't a pinned action", py_repr(value)));
    };
    if !is_sha(reference) {
        return Some(format!("{value} isn't pinned by commit"));
    }
    match tag {
        Some(tag) if pin(&format!("{action}@{tag}")) == Some(reference) => None,
        _ => Some(format!("{value} isn't in the pin table")),
    }
}

/// The step's own `run` keys, at the column of its `name`, not a nested
/// one (`env: {run: …}`), from the lines after its `name`.
fn step_runs(later: &[&str], column: usize) -> Vec<String> {
    let mut runs = Vec::new();
    for line in later {
        let indent = line.chars().count() - lstrip(line).chars().count();
        if !strip(line).is_empty() && indent < column {
            break;
        }
        if list_item(line) && indent < column + 1 {
            break;
        }
        if indent == column && lstrip(line).starts_with("run:") {
            runs.push(strip(line).to_owned());
        }
    }
    runs
}

/// Rewrites the four workflows to the pins, and dist's generated installs
/// to [`DIST_INSTALL`]. Every file is written; a value it can't pin is
/// listed and fails the run.
pub fn rewrite_workflows(root: &Path) -> Result<(), String> {
    let mut problems = Vec::new();
    for name in WORKFLOWS {
        let path = root.join(name);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{name}: {e}"))?;
        let (text, found) = rewrite(&text);
        problems.extend(found.into_iter().map(|p| format!("{name}: {p}")));
        std::fs::write(&path, text).map_err(|e| format!("{name}: {e}"))?;
    }
    for p in &problems {
        eprintln!("{p}");
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{} value(s) without a pin", problems.len()))
    }
}

/// One workflow's text rewritten to the pins, and the values it couldn't
/// pin.
pub fn rewrite(text: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(text.len());
    let mut problems = Vec::new();
    for line in splitlines(text, true) {
        if curl_comment(line) {
            continue;
        }
        let replaced;
        let line = if curl_dist(line) || matrix_dist(line) {
            let indent = &line[..line.len() - lstrip(line).len()];
            replaced = format!("{indent}run: {DIST_INSTALL}\n");
            replaced.as_str()
        } else {
            line
        };
        match pin_line(line) {
            Ok(Some(pinned)) => out.push_str(&pinned),
            Ok(None) => out.push_str(line),
            Err(problem) => {
                problems.push(problem);
                out.push_str(line);
            }
        }
    }
    (out, problems)
}

/// A `uses:` line with its value pinned (`Some`), left as it is (`None`),
/// or a value with no pin.
fn pin_line(line: &str) -> Result<Option<String>, String> {
    let Some((head, raw)) = uses_any(line) else {
        return Ok(None);
    };
    let (value, comment) = uses_value(raw);
    if value.starts_with("./") || is_digest(&value) {
        return Ok(None);
    }
    let Some((action, reference)) = split_ref(&value) else {
        return Err(format!("{value}: a `uses:` value this check doesn't read"));
    };
    let key = retag(&format!("{action}@{reference}")).to_owned();
    let (action, reference) = key.split_once('@').unwrap_or((&key, ""));
    if is_sha(reference) {
        return match comment {
            Some(tag) if pin(&format!("{action}@{tag}")) == Some(reference) => {
                Ok(Some(format!("{head}{action}@{reference} # {tag}\n")))
            }
            _ => Err(format!(
                "{action}@{reference}: a commit not in the pin table"
            )),
        };
    }
    match pin(&key) {
        Some(sha) => Ok(Some(format!("{head}{action}@{sha} # {reference}\n"))),
        None => Err(format!(
            "{key}: no pin (add it to PINS; `pins --resolve` looks it up)"
        )),
    }
}

/// Looks each pin's tag up with `git ls-remote` (network, read only, no
/// stored credentials and no prompt) and prints the table in [`PINS`]'s
/// form, for a maintainer to review before pinning a new tag's commit.
pub fn resolve(root: &Path) -> Result<(), String> {
    let mut wanted: BTreeSet<String> = PINS.iter().map(|(k, _)| (*k).to_owned()).collect();
    for name in WORKFLOWS {
        let text = std::fs::read_to_string(root.join(name)).map_err(|e| format!("{name}: {e}"))?;
        wanted.extend(splitlines(&text, false).into_iter().filter_map(wanted_key));
    }
    for key in wanted {
        let Some((action, tag)) = key.split_once('@') else {
            continue;
        };
        let repo = action.split('/').take(2).collect::<Vec<_>>().join("/");
        let out = crate::check::output(
            crate::check::command("git")
                .args(["-c", "credential.helper=", "ls-remote"])
                .arg(format!("https://github.com/{repo}"))
                .arg(format!("refs/tags/{tag}"))
                .arg(format!("refs/tags/{tag}^{{}}"))
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(std::process::Stdio::null()),
        )
        .map_err(|e| format!("git ls-remote {repo}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git ls-remote {repo} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        println!(
            "{}",
            table_row(&key, tag_commit(&String::from_utf8_lossy(&out.stdout), tag))
        );
    }
    Ok(())
}

/// The `action@tag` a workflow line asks `--resolve` to look up: its tag,
/// or for a commit its trailing tag comment (none: nothing to look up).
fn wanted_key(line: &str) -> Option<String> {
    let (_, raw) = uses_any(line)?;
    let (value, tag) = uses_value(raw);
    let (action, reference) = split_ref(&value)?;
    if is_sha(reference) {
        tag.map(|tag| format!("{action}@{tag}"))
    } else {
        Some(format!("{action}@{reference}"))
    }
}

/// The commit `ls-remote` output names for `tag`: an annotated tag's
/// peeled line, else the tag's own.
fn tag_commit<'a>(out: &'a str, tag: &str) -> Option<&'a str> {
    let refs: Vec<(&str, &str)> = out
        .split('\n')
        .filter_map(|l| l.split_once('\t'))
        .map(|(sha, name)| (name, sha))
        .collect();
    let find = |name: String| refs.iter().find(|(n, _)| *n == name).map(|(_, s)| *s);
    find(format!("refs/tags/{tag}^{{}}"))
        .filter(|s| !s.is_empty())
        .or_else(|| find(format!("refs/tags/{tag}")).filter(|s| !s.is_empty()))
}

fn table_row(key: &str, sha: Option<&str>) -> String {
    match sha {
        Some(sha) => format!("    (\"{key}\", \"{sha}\"),"),
        None => format!("    // {key}: no tag of that name"),
    }
}

// Hand-written matchers for the line shapes the check reads. `\s` and
// `\w` follow Python's str semantics, which the pinned cases were written
// against.

/// Python's `str.isspace`.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `\w` for a str pattern.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// Python's `str.splitlines`, with or without the line ends.
fn splitlines(text: &str, keepends: bool) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\r' => match chars.peek() {
                Some((_, '\n')) => {
                    chars.next();
                    i + 2
                }
                _ => i + 1,
            },
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => i + c.len_utf8(),
            _ => continue,
        };
        lines.push(if keepends {
            &text[start..end]
        } else {
            &text[start..i]
        });
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `^(\s*(?:-\s+)?uses:\s*)(.*?)\s*$`: the head through `uses:` and its
/// spaces, and the value with trailing whitespace dropped.
fn uses_any(line: &str) -> Option<(&str, &str)> {
    let mut rest = lstrip(line);
    if let Some(after) = rest.strip_prefix('-')
        && after.starts_with(is_space)
    {
        rest = lstrip(after);
    }
    let rest = lstrip(rest.strip_prefix("uses:")?);
    let head = &line[..line.len() - rest.len()];
    let body = rest.strip_suffix('\n').unwrap_or(rest);
    // `.` stops at a newline: one inside the value fails the match.
    let value = body.trim_end_matches(is_space);
    if value.contains('\n') {
        return None;
    }
    Some((head, value))
}

/// A `uses:` value and its trailing comment (a pin's tag).
fn uses_value(raw: &str) -> (String, Option<String>) {
    let (value, comment) = raw.split_once(" #").unwrap_or((raw, ""));
    let value = strip(value).trim_matches(|c| c == '\'' || c == '"');
    let comment = strip(comment);
    (
        value.to_owned(),
        (!comment.is_empty()).then(|| comment.to_owned()),
    )
}

/// `^([\w.-]+/[\w./-]+)@([^\s@]+)$`: an action and its ref.
fn split_ref(value: &str) -> Option<(&str, &str)> {
    let (action, reference) = value.split_once('@')?;
    let (owner, path) = action.split_once('/')?;
    let owner_ok = !owner.is_empty() && owner.chars().all(|c| is_word(c) || c == '.' || c == '-');
    let path_ok = !path.is_empty()
        && path
            .chars()
            .all(|c| is_word(c) || matches!(c, '.' | '/' | '-'));
    let ref_ok = !reference.is_empty() && !reference.chars().any(|c| is_space(c) || c == '@');
    (owner_ok && path_ok && ref_ok).then_some((action, reference))
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `^[0-9a-f]{40}$`.
fn is_sha(s: &str) -> bool {
    is_hex(s, 40)
}

/// `^docker://[^@\s]+@sha256:[0-9a-f]{64}$`.
fn is_digest(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("docker://") else {
        return false;
    };
    let Some((image, digest)) = rest.split_once('@') else {
        return false;
    };
    !image.is_empty()
        && !image.chars().any(is_space)
        && digest
            .strip_prefix("sha256:")
            .is_some_and(|d| is_hex(d, 64))
}

/// `^(\s*-?\s*)name:\s*Install dist\s*$`: the column of the step's keys.
fn dist_step(line: &str) -> Option<usize> {
    let mut rest = lstrip(line);
    if let Some(after) = rest.strip_prefix('-') {
        rest = lstrip(after);
    }
    let column = line[..line.len() - rest.len()].chars().count();
    let rest = lstrip(rest.strip_prefix("name:")?);
    let rest = rest.strip_prefix("Install dist")?;
    strip(rest).is_empty().then_some(column)
}

/// `^\s*-\s`: a list item.
fn list_item(line: &str) -> bool {
    lstrip(line)
        .strip_prefix('-')
        .is_some_and(|r| r.starts_with(is_space))
}

/// `(?:^|[\s{,\[])['"]?uses['"]?\s*:`: a `uses` key in any form, so one
/// [`uses_any`] doesn't read (a flow mapping, a quoted key, a space before
/// the colon) fails the check.
fn any_uses_key(line: &str) -> bool {
    let mut prev: Option<char> = None;
    for (i, c) in line.char_indices() {
        if prev.is_none_or(|p| is_space(p) || matches!(p, '{' | ',' | '['))
            && uses_key_at(&line[i..])
        {
            return true;
        }
        prev = Some(c);
    }
    false
}

fn uses_key_at(s: &str) -> bool {
    let s = s.strip_prefix(['\'', '"']).unwrap_or(s);
    let Some(s) = s.strip_prefix("uses") else {
        return false;
    };
    let s = s.strip_prefix(['\'', '"']).unwrap_or(s);
    lstrip(s).starts_with(':')
}

/// `\b` before byte `i` of `s`.
fn boundary(s: &str, i: usize) -> bool {
    let before = s[..i].chars().next_back().is_some_and(is_word);
    let after = s[i..].chars().next().is_some_and(is_word);
    before != after
}

/// Each `cargo\s+install\b` in `s`: (start, end).
fn installs(s: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (start, _) in s.match_indices("cargo") {
        let after = &s[start + 5..];
        let spaced = lstrip(after);
        if spaced.len() == after.len() {
            continue;
        }
        let at = s.len() - spaced.len();
        if spaced.starts_with("install") && boundary(s, at + 7) {
            found.push((start, at + 7));
        }
    }
    found
}

/// Each `\bcargo-dist\b` in `s`: (start, end).
fn dists(s: &str) -> Vec<(usize, usize)> {
    s.match_indices("cargo-dist")
        .map(|(start, m)| (start, start + m.len()))
        .filter(|&(start, end)| boundary(s, start) && boundary(s, end))
        .collect()
}

/// `cargo\s+install\b.*\bcargo-dist\b|\bcargo-dist\b.*\bcargo\s+install\b`.
fn cargo_dist(line: &str) -> bool {
    let installs = installs(line);
    let dists = dists(line);
    let first = installs
        .iter()
        .any(|&(_, end)| dists.iter().any(|&(start, _)| start >= end));
    let second = dists.iter().any(|&(_, end)| {
        installs
            .iter()
            .any(|&(start, _)| start >= end && boundary(line, start))
    });
    first || second
}

/// The leading whitespace, `run:` and at least one more whitespace: what
/// follows it.
fn run_value(line: &str) -> Option<&str> {
    let rest = lstrip(line).strip_prefix("run:")?;
    let value = lstrip(rest);
    (value.len() < rest.len()).then_some(value)
}

/// `^(\s*)run:\s+"curl [^"]*cargo-dist-installer\.sh \| sh"\s*$`: dist's
/// generated install.
fn curl_dist(line: &str) -> bool {
    let Some(inner) = run_value(line).and_then(|v| v.strip_prefix("\"curl ")) else {
        return false;
    };
    let Some((body, after)) = inner.split_once('"') else {
        return false;
    };
    body.ends_with("cargo-dist-installer.sh | sh") && strip(after).is_empty()
}

/// `^(\s*)run:\s+\$\{\{\s*matrix\.install_dist\.run\s*\}\}\s*$`.
fn matrix_dist(line: &str) -> bool {
    let Some(inner) = run_value(line).and_then(|v| v.strip_prefix("${{")) else {
        return false;
    };
    let Some(after) = lstrip(inner).strip_prefix("matrix.install_dist.run") else {
        return false;
    };
    lstrip(after)
        .strip_prefix("}}")
        .is_some_and(|rest| strip(rest).is_empty())
}

/// The generated install step's comment about `curl`, gone with the curl.
fn curl_comment(line: &str) -> bool {
    let Some(text) = lstrip(line).strip_prefix("# ") else {
        return false;
    };
    let text = strip(text);
    text == "we specify bash to get pipefail; it guards against the `curl` command"
        || text == "failing. otherwise `sh` won't catch that `curl` returned non-0"
}

/// Python's `repr` of a str, for messages naming a value as the script
/// did.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: &str = "      - name: Install dist\n        run: ";

    fn step(run: &str) -> String {
        format!("{STEP}{run}\n")
    }

    /// The script's 22 self-test cases: (passes, workflow text).
    fn cases() -> Vec<(bool, String)> {
        let sha = pin("actions/checkout@v6").unwrap();
        vec![
            (true, format!("      - uses: actions/checkout@{sha} # v6\n")),
            (true, "      - uses: ./.github/actions/local\n".into()),
            (
                true,
                format!("      - uses: docker://alpine@sha256:{}\n", "a".repeat(64)),
            ),
            (true, step(DIST_INSTALL)),
            (false, "      - uses: actions/checkout@v6\n".into()),
            (false, "      - uses: \"actions/checkout@v6\"\n".into()),
            (
                false,
                "      - uses: actions/checkout@v6 # checkout the repository\n".into(),
            ),
            (false, format!("      - uses: actions/checkout@{sha}\n")),
            (
                false,
                format!("      - uses: actions/checkout@{} # v6\n", "b".repeat(40)),
            ),
            (false, "      - uses: docker://alpine:3\n".into()),
            (
                false,
                "      - uses: pypa/gh-action-pypi-publish@release/v1\n".into(),
            ),
            (false, step("cargo install cargo-dist --locked")),
            (
                false,
                step("cargo install cargo-dist --version 0.31.0 --locked"),
            ),
            (false, step("cargo install cargo-dist --version 0.32.0")),
            (
                false,
                "      - name: Install dist\n        run: |\n          curl -LsSf https://x/cargo-dist-installer.sh | sh\n".into(),
            ),
            (
                false,
                "      - name: Install dist\n        run: ${{ matrix.install_dist.run }}\n".into(),
            ),
            (
                false,
                "      - {uses: pypa/gh-action-pypi-publish@release/v1}\n".into(),
            ),
            (false, "      - 'uses': actions/checkout@v6\n".into()),
            (false, "      - uses : actions/checkout@v6\n".into()),
            (
                false,
                format!(
                    "      - name: Install dist\n        env:\n          run: {DIST_INSTALL}\n        run: echo skipped\n"
                ),
            ),
            (
                false,
                "    steps: [uses: pypa/gh-action-pypi-publish@release/v1]\n".into(),
            ),
            (
                false,
                step("cargo install --locked --version 0.32.0 cargo-dist"),
            ),
        ]
    }

    #[test]
    fn the_checker_passes_and_fails_the_scripts_cases() {
        let cases = cases();
        assert_eq!(cases.len(), 22);
        for (passes, text) in cases {
            let problems = check_text("case", &text);
            assert_eq!(problems.is_empty(), passes, "{text}{problems:?}");
        }
    }

    #[test]
    fn an_unpinned_workflow_fails_naming_each_line() {
        let text = format!(
            "name: ci\non: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - uses: {}\n      - uses: actions/setup-node@v4\n      - name: Install dist\n        run: curl -LsSf https://x/cargo-dist-installer.sh | sh\n",
            pinned("actions/checkout@v4").unwrap()
        );
        let problems = check_text("ci.yml", &text);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].starts_with("ci.yml:7: actions/checkout@v4 isn't pinned by commit"));
        assert!(problems[1].starts_with("ci.yml:9: "));
        assert!(problems[2].starts_with("ci.yml:10: this step must run exactly"));
        assert!(problems[3].starts_with("ci.yml:11: installs dist another way"));
    }

    #[test]
    fn the_repositorys_workflows_are_pinned() {
        let root = crate::checkout().unwrap();
        check(&root).unwrap();
    }

    #[test]
    fn the_table_is_well_formed() {
        assert!(DIST_INSTALL.contains(&format!("--version {DIST_VERSION} ")));
        let keys: BTreeSet<&str> = PINS.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys.len(), PINS.len(), "one pin per action@tag");
        for (key, sha) in PINS {
            assert!(split_ref(key).is_some_and(|(_, r)| !is_sha(r)), "{key}");
            assert!(is_sha(sha), "{key}");
        }
        for (_, to) in RETAG {
            assert!(pin(to).is_some(), "{to}");
        }
        assert_eq!(
            pinned("actions/setup-node@v4").unwrap(),
            "actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020 # v4"
        );
        assert_eq!(pinned("actions/setup-node@v99"), None);
    }

    #[test]
    fn rewrite_pins_tags_retags_and_replaces_dists_install() {
        let text = "steps:\n  - uses: actions/checkout@v6\n  - uses: \"pypa/gh-action-pypi-publish@release/v1\"\n  - uses: ./local\n  - name: Install dist\n    # we specify bash to get pipefail; it guards against the `curl` command\n    # failing. otherwise `sh` won't catch that `curl` returned non-0\n    shell: bash\n    run: \"curl --proto '=https' -LsSf https://x/cargo-dist-installer.sh | sh\"\n  - name: Build\n    run: ${{ matrix.install_dist.run }}\n";
        let (out, problems) = rewrite(text);
        assert!(problems.is_empty(), "{problems:?}");
        let want = format!(
            "steps:\n  - uses: {}\n  - uses: {}\n  - uses: ./local\n  - name: Install dist\n    shell: bash\n    run: {DIST_INSTALL}\n  - name: Build\n    run: {DIST_INSTALL}\n",
            pinned("actions/checkout@v6").unwrap(),
            pinned("pypa/gh-action-pypi-publish@v1.13.0").unwrap(),
        );
        assert_eq!(out, want);
        assert!(check_text("w", &want).is_empty());
        // Already pinned: unchanged.
        assert_eq!(rewrite(&want), (want, Vec::new()));
    }

    #[test]
    fn rewrite_lists_values_it_cant_pin() {
        let (out, problems) = rewrite(&format!(
            "- uses: actions/checkout@v99\n- uses: actions/checkout@{} # v6\n- uses: x\n",
            "c".repeat(40)
        ));
        assert_eq!(
            problems,
            [
                "actions/checkout@v99: no pin (add it to PINS; `pins --resolve` looks it up)"
                    .to_owned(),
                format!(
                    "actions/checkout@{}: a commit not in the pin table",
                    "c".repeat(40)
                ),
                "x: a `uses:` value this check doesn't read".to_owned(),
            ]
        );
        assert!(out.starts_with("- uses: actions/checkout@v99\n"));
    }

    #[test]
    fn resolve_reads_the_peeled_commit_first() {
        let out = "aaaa\trefs/tags/v1\nbbbb\trefs/tags/v1^{}\n";
        assert_eq!(tag_commit(out, "v1"), Some("bbbb"));
        assert_eq!(tag_commit("aaaa\trefs/tags/v1\n", "v1"), Some("aaaa"));
        assert_eq!(tag_commit("", "v1"), None);
        assert_eq!(table_row("a/b@v1", Some("cc")), "    (\"a/b@v1\", \"cc\"),");
        assert_eq!(
            table_row("a/b@v1", None),
            "    // a/b@v1: no tag of that name"
        );
        let sha = pin("actions/checkout@v4").unwrap();
        assert_eq!(
            wanted_key(&format!("  - uses: actions/checkout@{sha} # v4")).as_deref(),
            Some("actions/checkout@v4")
        );
        assert_eq!(
            wanted_key("  - uses: a/b@main").as_deref(),
            Some("a/b@main")
        );
        assert_eq!(wanted_key(&format!("  - uses: a/b@{sha}")), None);
    }

    #[test]
    fn lines_split_as_python_splits_them() {
        assert_eq!(splitlines("a\r\nb\rc\n", false), ["a", "b", "c"]);
        assert_eq!(splitlines("a\r\nb\rc", true), ["a\r\n", "b\r", "c"]);
        assert_eq!(splitlines("", false), Vec::<&str>::new());
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'\""), "'a\\'\"'");
    }
}
