//! `xtask notices`: writes THIRD_PARTY_NOTICES.md, the license notices of
//! every crate the `mdkg` binary is built from, for every release target,
//! as the MIT, BSD and Apache licenses of those crates ask of anyone
//! shipping them. `notices --check` fails when the file isn't what it
//! would write.
//!
//! `cargo metadata` resolves the locked graph once, and each
//! crate's own license and notice files are read from Cargo's unpacked
//! sources. `cargo fetch --locked` runs first, offline when the
//! cache has the sources, so a cache a native build filled is enough when
//! nothing is missing, and the registry fills the rest. Only normal
//! dependencies count: what a build or test needs but doesn't ship (build
//! scripts' and dev dependencies) is left out. The file names no local
//! paths.
//!
//! scripts/third-party-notices.py keeps `--check-wheel` (pypi.yml runs it
//! on every wheel): it reads the bundled-library table this module writes
//! into the wheel's copy of the notices.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// The file written, at the checkout's top.
pub const OUT: &str = "THIRD_PARTY_NOTICES.md";

/// The package whose shipped dependencies are listed.
const BINARY: &str = "mdkg";

/// The release targets (dist-workspace.toml).
pub const TARGETS: [&str; 6] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
];

/// A shared library a wheel carries beside the binary (auditwheel's
/// `<package>.libs/<stem>-<hash>.so.<n>`), which isn't a crate.
#[derive(Debug, Clone, Copy)]
pub struct Bundled {
    pub stem: &'static str,
    pub project: &'static str,
    /// The build image's package it comes from.
    pub package: &'static str,
    /// Its SPDX license.
    pub license: &'static str,
    /// Where its corresponding source is (https).
    pub source: &'static str,
}

/// The libraries the wheels bundle: none. The Linux wheels build without
/// FIDO2, whose hidapi backend would bring in libudev and the system
/// libraries it links (decided 2026-11-03, #17661). A library added here
/// is listed in THIRD_PARTY_NOTICES.md (pypi.yml's `--check-wheel` reads
/// that table), and needs its license texts and corresponding source
/// arranged first.
pub const BUNDLED: &[Bundled] = &[];

/// The heading of the bundled-library table, which `--check-wheel` reads.
pub const BUNDLED_HEADING: &str = "## Libraries bundled in the wheels";

/// A crate the binary is built from, as `cargo metadata` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crate {
    pub id: String,
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub license_file: Option<String>,
    pub manifest_path: PathBuf,
}

/// One crate's notice files, read: each file's name and its text.
#[derive(Debug, Clone)]
pub struct Notices {
    pub krate: Crate,
    pub files: Vec<(String, String)>,
}

/// The rendered file and the crates it lists.
#[derive(Debug)]
pub struct Rendered {
    pub text: String,
    pub crates: Vec<Notices>,
}

/// Fails when THIRD_PARTY_NOTICES.md isn't what [`write`] would write
/// for the current Cargo.lock.
pub fn check(root: &Path) -> Result<(), String> {
    check_with(root, &|name| tool_command(root, name))
}

pub(crate) fn check_with(root: &Path, tool: &dyn Fn(&str) -> Command) -> Result<(), String> {
    let rendered = render_with(tool)?;
    compare(&root.join(OUT), &rendered.text)?;
    println!("{OUT} is current ({} crates)", rendered.crates.len());
    Ok(())
}

/// The file at `path` against the rendered text. A missing file is an
/// empty one; line ends read as the script read them (`\r\n` and `\r` as
/// `\n`).
pub fn compare(path: &Path, text: &str) -> Result<(), String> {
    let current = match std::fs::read(path) {
        Ok(bytes) => universal_newlines(&String::from_utf8_lossy(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if current != text {
        return Err(format!(
            "{OUT} is stale: run `cargo run --quiet --locked -p mdkg-xtask -- notices`"
        ));
    }
    Ok(())
}

/// Regenerates THIRD_PARTY_NOTICES.md, listing the crates with no notice
/// file of their own.
pub fn write(root: &Path) -> Result<(), String> {
    let rendered = render(root)?;
    std::fs::write(root.join(OUT), &rendered.text).map_err(|e| format!("{OUT}: {e}"))?;
    let missing: Vec<&Crate> = rendered
        .crates
        .iter()
        .filter(|n| n.files.is_empty())
        .map(|n| &n.krate)
        .collect();
    println!(
        "wrote {OUT}: {} crates, {} without a notice file",
        rendered.crates.len(),
        missing.len()
    );
    for c in missing {
        println!(
            "  no notice file: {} {} ({})",
            c.name,
            c.version,
            c.license.as_deref().unwrap_or("None")
        );
    }
    Ok(())
}

/// The notices for the checkout's Cargo.lock: every target's shipped
/// crates, with their notice files read from Cargo's sources.
pub fn render(root: &Path) -> Result<Rendered, String> {
    render_with(&|name| tool_command(root, name))
}

fn render_with(tool: &dyn Fn(&str) -> Command) -> Result<Rendered, String> {
    let mut crates: BTreeMap<String, Crate> = BTreeMap::new();
    let meta = metadata(tool)?;
    for target in TARGETS {
        let cfg = crate::check::capture(tool("rustc").args(["--print", "cfg", "--target", target]))
            .map_err(|e| e.message().to_owned())?;
        let cfg = std::str::from_utf8(&cfg).map_err(|e| format!("rustc cfg: {e}"))?;
        let facts = cfg.lines().collect();
        for c in shipped_where(&meta, |condition| matches_target(condition, target, &facts))? {
            crates.insert(c.id.clone(), c);
        }
    }
    let mut crates: Vec<Crate> = crates.into_values().collect();
    crates.sort_by(|a, b| (&a.name, &a.version, &a.id).cmp(&(&b.name, &b.version, &b.id)));
    let crates = crates
        .into_iter()
        .map(|krate| {
            let files = notice_files(&krate)?
                .into_iter()
                .map(|f| read_notice(&f))
                .collect::<Result<_, _>>()?;
            Ok(Notices { krate, files })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Rendered {
        text: render_text(&crates, BUNDLED),
        crates,
    })
}

/// Standalone notices commands use the caller's environment.
fn tool_command(root: &Path, name: &str) -> Command {
    let mut cmd = crate::check::command(name);
    cmd.current_dir(root);
    cmd
}

fn run_cargo(mut cargo: Command, args: &[&str]) -> Result<Output, String> {
    crate::check::output(cargo.args(args).stdin(Stdio::null()))
        .map_err(|e| format!("cargo {}: {e}", args.join(" ")))
}

/// Unfiltered offline metadata needs the locked sources for all platforms.
fn fetch(tool: &dyn Fn(&str) -> Command) -> Result<(), String> {
    let mut last = None;
    for offline in [true, false] {
        let mut args = vec!["fetch", "--locked"];
        if offline {
            args.push("--offline");
        }
        let out = run_cargo(tool("cargo"), &args)?;
        if out.status.success() {
            return Ok(());
        }
        last = Some(out);
    }
    let stderr = last.map(|o| String::from_utf8_lossy(&o.stderr).into_owned());
    Err(format!(
        "cargo fetch --locked failed:\n{}",
        stderr.unwrap_or_default()
    ))
}

fn metadata(tool: &dyn Fn(&str) -> Command) -> Result<Value, String> {
    fetch(tool)?;
    let args = ["metadata", "--format-version", "1", "--offline", "--locked"];
    let out = run_cargo(tool("cargo"), &args)?;
    if !out.status.success() {
        return Err(format!(
            "cargo {} failed ({}):\n{}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

/// Cargo emits either a literal triple or a normalized cfg expression. Match
/// atoms against rustc's actual facts (including target features and atomics).
fn matches_target(condition: &str, triple: &str, facts: &BTreeSet<&str>) -> Result<bool, String> {
    let Some(expr) = condition.strip_prefix("cfg(") else {
        return Ok(condition == triple);
    };
    fn eval(input: &mut &str, facts: &BTreeSet<&str>) -> Option<bool> {
        let start = input.trim_start();
        let end = start
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(start.len());
        let name = start.get(..end).filter(|s| !s.is_empty())?;
        *input = start[end..].trim_start();
        if let Some(rest) = input.strip_prefix('=') {
            let rest = rest.trim_start().strip_prefix('"')?;
            let (value, tail) = rest.split_once('"')?;
            *input = tail.trim_start();
            return Some(facts.contains(format!("{name}=\"{value}\"").as_str()));
        }
        let Some(rest) = input.strip_prefix('(') else {
            return Some(match name {
                "true" => true,
                "false" => false,
                _ => facts.contains(name),
            });
        };
        *input = rest.trim_start();
        let mut values = Vec::new();
        while !input.starts_with(')') {
            values.push(eval(input, facts)?);
            if let Some(rest) = input.strip_prefix(',') {
                *input = rest.trim_start();
            } else {
                break;
            }
        }
        *input = input.strip_prefix(')')?.trim_start();
        match name {
            "all" => Some(values.iter().all(|v| *v)),
            "any" => Some(values.iter().any(|v| *v)),
            "not" if values.len() == 1 => Some(!values[0]),
            _ => None,
        }
    }
    let mut input = expr;
    eval(&mut input, facts)
        .filter(|_| input == ")")
        .ok_or_else(|| format!("unsupported Cargo platform predicate {condition}"))
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The packages the binary is built from: a walk over normal dependency
/// edges from the binary's package, workspace members left out.
pub fn shipped(meta: &Value) -> Result<Vec<Crate>, String> {
    shipped_where(meta, |_| Ok(true))
}

fn shipped_where(
    meta: &Value,
    matches: impl Fn(&str) -> Result<bool, String>,
) -> Result<Vec<Crate>, String> {
    let list = |key: &str| meta.get(key).and_then(Value::as_array);
    let packages = list("packages").ok_or("cargo metadata: no packages")?;
    let members: BTreeSet<&str> = list("workspace_members")
        .ok_or("cargo metadata: no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let nodes: BTreeMap<&str, &Value> = meta
        .pointer("/resolve/nodes")
        .and_then(Value::as_array)
        .ok_or("cargo metadata: no resolve")?
        .iter()
        .filter_map(|n| Some((n.get("id")?.as_str()?, n)))
        .collect();
    fn id_of(p: &Value) -> Option<&str> {
        p.get("id").and_then(Value::as_str)
    }
    let root = packages
        .iter()
        .filter_map(|p| Some((id_of(p)?, p)))
        .find(|(id, p)| {
            p.get("name").and_then(Value::as_str) == Some(BINARY) && members.contains(id)
        })
        .map(|(id, _)| id)
        .ok_or(format!("cargo metadata: no workspace package {BINARY}"))?;
    let mut seen = BTreeSet::new();
    let mut todo = vec![root];
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let node = nodes
            .get(id)
            .ok_or(format!("cargo metadata: {id} isn't resolved"))?;
        for dep in node
            .get("deps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kinds = dep["dep_kinds"]
                .as_array()
                .ok_or("cargo metadata: no dep_kinds")?;
            for kind in kinds {
                if kind["kind"].is_null()
                    && match kind["target"].as_str() {
                        Some(target) => matches(target)?,
                        None => true,
                    }
                {
                    todo.push(
                        dep["pkg"]
                            .as_str()
                            .ok_or("cargo metadata: no dependency id")?,
                    );
                    break;
                }
            }
        }
    }
    packages
        .iter()
        .filter(|p| id_of(p).is_some_and(|id| seen.contains(id) && !members.contains(id)))
        .map(|p| {
            let id = id_of(p).unwrap_or_default().to_owned();
            Ok(Crate {
                name: text_field(p, "name").ok_or(format!("{id}: no name"))?,
                version: text_field(p, "version").ok_or(format!("{id}: no version"))?,
                license: text_field(p, "license"),
                license_file: text_field(p, "license_file"),
                manifest_path: text_field(p, "manifest_path")
                    .ok_or(format!("{id}: no manifest_path"))?
                    .into(),
                id,
            })
        })
        .collect()
}

/// `^(licen[cs]e|copying|notice|unlicense|copyright)([-._].*)?$`, any
/// case: a license or notice file's name.
fn is_notice_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "licence",
        "license",
        "copying",
        "notice",
        "unlicense",
        "copyright",
    ]
    .iter()
    .any(|word| {
        lower.strip_prefix(word).is_some_and(|rest| {
            // `.` stops at a newline; `$` takes one at the very end.
            let rest = rest.strip_suffix('\n').unwrap_or(rest);
            rest.is_empty() || (rest.starts_with(['-', '.', '_']) && !rest.contains('\n'))
        })
    })
}

/// A crate's license and notice files: those beside its manifest named
/// like one, and its `license-file`, ordered by name in any case.
pub fn notice_files(krate: &Crate) -> Result<Vec<PathBuf>, String> {
    let folder = krate.manifest_path.parent().unwrap_or(Path::new("/"));
    let entries = std::fs::read_dir(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("{}: {e}", folder.display()))?
            .path();
        let named = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_notice_name);
        if named && path.is_file() {
            files.push(path);
        }
    }
    if let Some(named) = &krate.license_file {
        let named = folder.join(named);
        if named.is_file() && !files.iter().any(|f| f == &named) {
            files.push(named);
        }
    }
    files.sort_by_key(|f| {
        let name = f.file_name().map(|n| n.to_string_lossy().to_lowercase());
        (name, f.clone())
    });
    Ok(files)
}

/// `\r\n` and `\r` as `\n`, as a text-mode read gives them.
fn universal_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Python's `str.isspace`, which the notices' trimming used.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// A notice file's name and its text: UTF-8 (invalid bytes replaced),
/// newlines normalized, surrounding whitespace dropped.
fn read_notice(path: &Path) -> Result<(String, String), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = universal_newlines(&String::from_utf8_lossy(&bytes));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((name, text.trim_matches(is_space).to_owned()))
}

/// The notice key: the text's SHA-256, first 12 hex digits.
fn key(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..12]
        .to_owned()
}

/// The file's text for `crates` (sorted), each distinct notice text
/// once with the crates that carry it, and `bundled`'s table when it
/// lists any.
pub fn render_text(crates: &[Notices], bundled: &[Bundled]) -> String {
    // key -> (file name, text, carriers), in first-seen order.
    let mut texts: BTreeMap<String, (String, String, Vec<String>)> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut lines: Vec<String> = [
        "# Third-party notices",
        "",
        "mdkg is built from the open-source crates below. Their licenses ask",
        "that their notices travel with the program; they do, here. mdkg's own",
        "license is in LICENSE. Generated by `scripts/third-party-notices.py`;",
        "don't edit it by hand.",
        "",
        "## Crates",
        "",
        "| Crate | Version | License | Notices |",
        "|---|---|---|---|",
    ]
    .map(str::to_owned)
    .to_vec();
    for Notices { krate, files } in crates {
        let mut refs = Vec::new();
        for (name, text) in files {
            let k = key(text);
            let entry = texts.entry(k.clone()).or_insert_with(|| {
                order.push(k.clone());
                (name.clone(), text.clone(), Vec::new())
            });
            entry.2.push(format!("{} {}", krate.name, krate.version));
            refs.push(k);
        }
        let notes = if refs.is_empty() {
            "none in the crate; see its license".to_owned()
        } else {
            refs.iter()
                .map(|k| format!("[{k}](#notice-{k})"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let license = krate
            .license
            .as_deref()
            .filter(|l| !l.is_empty())
            .unwrap_or("see notices");
        lines.push(format!(
            "| {} | {} | {license} | {notes} |",
            krate.name, krate.version
        ));
    }
    if !bundled.is_empty() {
        lines.extend(
            [
                "",
                BUNDLED_HEADING,
                "",
                "| Library | Project | Build-image package | License | Source |",
                "|---|---|---|---|---|",
            ]
            .map(str::to_owned),
        );
        lines.extend(bundled.iter().map(|b| {
            format!(
                "| {} | {} | {} | {} | {} |",
                b.stem, b.project, b.package, b.license, b.source
            )
        }));
    }
    lines.extend(["", "## Notices", ""].map(str::to_owned));
    for k in &order {
        let (name, text, users) = &texts[k];
        lines.extend([
            format!("<a id=\"notice-{k}\"></a>"),
            format!("### {k}: {name}"),
            String::new(),
            format!("Carried by: {}.", users.join(", ")),
            String::new(),
            "```text".to_owned(),
            text.replace("```", "'''"),
            "```".to_owned(),
            String::new(),
        ]);
    }
    let joined = lines.join("\n");
    format!("{}\n", joined.trim_end_matches(is_space))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo metadata --filter-platform aarch64-apple-darwin`, captured
    /// once and trimmed to ten packages (paths made neutral): mdkg and
    /// mdkg-format (members), normal dependencies (clap, serde, sha2
    /// 0.10, rusqlite and its libsqlite3-sys), a build dependency (cc),
    /// dev dependencies (libproc, proptest) and an unreached sha2 0.11.
    const METADATA: &str = include_str!("notices/metadata.json");

    fn fixture() -> Value {
        serde_json::from_str(METADATA).unwrap()
    }

    fn names(crates: &[Crate]) -> Vec<String> {
        let mut names: Vec<String> = crates
            .iter()
            .map(|c| format!("{} {}", c.name, c.version))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_normal_dependencies_of_the_binary_ship() {
        let crates = shipped(&fixture()).unwrap();
        assert_eq!(
            names(&crates),
            [
                "clap 4.6.7",
                "libsqlite3-sys 0.37.0",
                "rusqlite 0.39.0",
                "serde 1.0.229",
                "sha2 0.10.9"
            ]
        );
        let serde = crates.iter().find(|c| c.name == "serde").unwrap();
        assert_eq!(
            serde.manifest_path,
            Path::new("/cargo/registry/src/index/serde-1.0.229/Cargo.toml")
        );
        assert_eq!(serde.license.as_deref(), Some("MIT OR Apache-2.0"));
    }

    #[test]
    fn platform_edges_match_one_release_target_at_a_time() {
        let facts = ["unix", r#"target_os="macos""#, r#"target_arch="aarch64""#].into();
        for (expr, expected) in [
            (TARGETS[0], true),
            (TARGETS[1], false),
            ("cfg(any())", false),
            ("cfg(all())", true),
            ("cfg(true)", true),
            ("cfg(false)", false),
            ("cfg(not(false))", true),
            ("cfg(all(true, unix))", true),
            ("cfg(any(false, windows))", false),
            (
                r#"cfg(all(unix, not(windows), any(target_os = "linux", target_os = "macos")))"#,
                true,
            ),
            (
                r#"cfg(all(target_arch = "aarch64", target_os = "linux"))"#,
                false,
            ),
        ] {
            assert_eq!(
                matches_target(expr, TARGETS[0], &facts),
                Ok(expected),
                "{expr}"
            );
        }
        assert!(matches_target("cfg(not(unix, windows))", TARGETS[0], &facts).is_err());
    }

    #[test]
    fn metadata_without_the_binary_is_refused() {
        let mut meta = fixture();
        meta["workspace_members"] = serde_json::json!([]);
        assert!(
            shipped(&meta)
                .unwrap_err()
                .contains("no workspace package mdkg")
        );
    }

    fn krate(name: &str, version: &str, license: Option<&str>) -> Crate {
        Crate {
            id: format!("{name}@{version}"),
            name: name.into(),
            version: version.into(),
            license: license.map(Into::into),
            license_file: None,
            manifest_path: PathBuf::new(),
        }
    }

    fn sample() -> Vec<Notices> {
        let mit = "MIT License\n\nCopyright (c) x".to_owned();
        vec![
            Notices {
                krate: krate("a", "1.0.0", Some("MIT")),
                files: vec![("LICENSE-MIT".into(), mit.clone())],
            },
            Notices {
                krate: krate("b", "0.2.0", None),
                files: vec![],
            },
            Notices {
                krate: krate("c", "3.0.0", Some("MIT OR Apache-2.0")),
                files: vec![
                    ("LICENSE".into(), mit),
                    ("NOTICE".into(), "a ```fence``` inside".into()),
                ],
            },
        ]
    }

    #[test]
    fn render_lists_each_text_once_with_its_carriers() {
        let text = render_text(&sample(), &[]);
        let mit = key("MIT License\n\nCopyright (c) x");
        let notice = key("a ```fence``` inside");
        let want = format!(
            "# Third-party notices

mdkg is built from the open-source crates below. Their licenses ask
that their notices travel with the program; they do, here. mdkg's own
license is in LICENSE. Generated by `scripts/third-party-notices.py`;
don't edit it by hand.

## Crates

| Crate | Version | License | Notices |
|---|---|---|---|
| a | 1.0.0 | MIT | [{mit}](#notice-{mit}) |
| b | 0.2.0 | see notices | none in the crate; see its license |
| c | 3.0.0 | MIT OR Apache-2.0 | [{mit}](#notice-{mit}), [{notice}](#notice-{notice}) |

## Notices

<a id=\"notice-{mit}\"></a>
### {mit}: LICENSE-MIT

Carried by: a 1.0.0, c 3.0.0.

```text
MIT License

Copyright (c) x
```

<a id=\"notice-{notice}\"></a>
### {notice}: NOTICE

Carried by: c 3.0.0.

```text
a '''fence''' inside
```
"
        );
        assert_eq!(text, want);
        assert_eq!(mit.len(), 12);
        assert!(!text.contains(BUNDLED_HEADING));
    }

    #[test]
    fn a_bundled_library_gets_its_table() {
        let bundled = [Bundled {
            stem: "libudev",
            project: "systemd",
            package: "systemd-libs",
            license: "LGPL-2.1-or-later",
            source: "https://example.invalid/systemd",
        }];
        let text = render_text(&sample(), &bundled);
        assert!(text.contains(&format!(
            "\n\n{BUNDLED_HEADING}\n\n| Library | Project | Build-image package | License | Source |\n|---|---|---|---|---|\n| libudev | systemd | systemd-libs | LGPL-2.1-or-later | https://example.invalid/systemd |\n\n## Notices\n"
        )));
        for b in BUNDLED {
            assert!(b.source.starts_with("https://"), "{}", b.stem);
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtask-notices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_stale_notice_fails_the_check() {
        let dir = temp("stale");
        let text = render_text(&sample(), &[]);
        let path = dir.join(OUT);
        assert!(compare(&path, &text).unwrap_err().contains("is stale"));
        std::fs::write(&path, &text).unwrap();
        compare(&path, &text).unwrap();
        // Read as text: CRLF line ends compare equal, as the script read them.
        std::fs::write(&path, text.replace('\n', "\r\n")).unwrap();
        compare(&path, &text).unwrap();
        let stale = text.replace("| b | 0.2.0 |", "| b | 0.1.0 |");
        std::fs::write(&path, stale).unwrap();
        assert!(compare(&path, &text).unwrap_err().contains("is stale"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notice_files_are_found_by_name_and_license_file() {
        let dir = temp("files");
        for name in [
            "LICENSE-MIT",
            "license.txt",
            "COPYING",
            "Notice",
            "UNLICENSE",
            "COPYRIGHT",
            "LICENCE_APACHE",
            "notices",
            "LICENSEE",
            "README.md",
            "Cargo.toml",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        std::fs::create_dir(dir.join("LICENSES")).unwrap();
        std::fs::create_dir(dir.join("legal")).unwrap();
        std::fs::write(dir.join("legal/TERMS"), "x").unwrap();
        let mut c = krate("x", "1.0.0", None);
        c.manifest_path = dir.join("Cargo.toml");
        c.license_file = Some("legal/TERMS".into());
        let found = notice_files(&c).unwrap();
        let names: Vec<String> = found
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "COPYING",
                "COPYRIGHT",
                "LICENCE_APACHE",
                "LICENSE-MIT",
                "license.txt",
                "Notice",
                "TERMS",
                "UNLICENSE"
            ]
        );
        // A license-file that is also found by name is listed once.
        c.license_file = Some("./COPYING".into());
        assert_eq!(notice_files(&c).unwrap().len(), 7);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notice_text_reads_as_text() {
        let dir = temp("read");
        let path = dir.join("LICENSE");
        std::fs::write(&path, b"\r\n  a\r\nb\rc\xff \n\n").unwrap();
        let (name, text) = read_notice(&path).unwrap();
        assert_eq!(name, "LICENSE");
        assert_eq!(text, "a\nb\nc\u{fffd}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Compare the real release notices byte for byte.
    #[test]
    #[ignore = "reads the complete locked dependency graph and its license files"]
    fn the_repositorys_notices_are_current() {
        let root = crate::checkout().unwrap();
        let rendered = render(&root).unwrap();
        assert!(std::fs::read(root.join(OUT)).unwrap() == rendered.text.as_bytes());
    }
}
