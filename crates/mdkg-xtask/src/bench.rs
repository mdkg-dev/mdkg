//! `xtask bench-calls`: warm timings of mdkg read calls on one graph, for
//! the benchmark checklist.
//!
//! ```text
//! bench-calls --root <graph> [--root <graph>] --bin <mdkg> [--bin <mdkg>] [--runs N] [--raw <file>] -- '<call>' ...
//! bench-calls --copy <repository> [--scratch <folder>] [--keep] --bin <mdkg> ... -- '<call>' ...
//! ```
//!
//! Each call is one quoted argument, split on whitespace (`'list --fields
//! id,title --json'`). With one `--bin` it prints each call's median and
//! range. With two it alternates them run by run (A/B on the same graph
//! and load) and says whether both printed the same output. Every timed
//! run is checked against its binary's warm-up run: a row counts the runs
//! that exited non-zero and those whose output differed (pin MDKG_NOW_MS
//! for calls that print ages), and the command fails if any run failed.
//! Rows carry no load average (the Python script's last column): macOS
//! has no read of it that starts no process, and Linux's `/proc` read is
//! a process-table site to the guard; note the machine's load beside a
//! timing yourself.
//!
//! Repeat `--root` for A/B copies of the same graph when a writable open
//! changes the store (for example, backfilling an index). Otherwise both
//! binaries use the one root. `--raw <file>` appends warm and timed JSONL
//! rows with output digests, counts and exit codes, without
//! retaining response bodies.
//!
//! Read calls only. Never point a build of a branch at a live coordinator
//! store: time a copy. `--copy` makes one: it copies a repository (a clone
//! or a fixture with its own git folder; a linked worktree is refused,
//! since its copy would still use the original's git folder and store)
//! into a fresh folder, without its SQLite stores, times the calls there
//! and removes it after. **A copy measures fresh coordination state, never
//! the source's populated store** (F6): a store is read only through
//! mdkg-coord-sqlite's guarded opens, and mdkg-api offers no store-owned
//! copy to another place (its one snapshot entry point writes beside the
//! source store, for migrations), so the copy has no store and its calls
//! start on no coordination state. The output says so before the table,
//! naming how many store files were left out, and each `--raw` row
//! carries `"coordination": "fresh"` (`"as found"` under `--root`);
//! timing a populated store takes `--root` on a repository whose store no
//! mdkg is using. `--keep` keeps the copy. Links are copied as links, so a
//! repository with a link that leads outside it (a coordinator folder
//! behind an absolute link, say) is refused: its copy would still reach
//! the original. With two `--bin`, each binary gets a copy of its own. The
//! fresh folder is made in `--scratch`, by default the system's temporary
//! folder (TMPDIR), and never inside a git work tree: a repository nested
//! in an agent's worktree makes the supervisor refuse that agent's turns.
//! An agent's own scratch folder is outside every worktree (`mdkg scratch path`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Instant;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// `xtask bench-calls`'s arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct BenchArgs {
    /// Graph folder; once for both binaries, or once per binary.
    #[arg(
        long,
        value_name = "GRAPH",
        required_unless_present = "copy",
        conflicts_with = "copy"
    )]
    pub root: Vec<PathBuf>,
    /// Time fresh copies of this repository instead, one per binary. A copy
    /// holds no coordination store, so its timings are of fresh
    /// coordination state, never the source's populated store.
    #[arg(long, value_name = "REPOSITORY")]
    pub copy: Option<PathBuf>,
    /// With --copy: where the copies go (default: TMPDIR).
    #[arg(long, value_name = "FOLDER")]
    pub scratch: Option<PathBuf>,
    /// With --copy: keep the copies.
    #[arg(long)]
    pub keep: bool,
    /// An mdkg binary; twice for A/B.
    #[arg(long = "bin", value_name = "MDKG", required = true)]
    pub bins: Vec<PathBuf>,
    /// Timed runs per binary and call, after one warm-up run.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    pub runs: u32,
    /// Append per-run timing, exit and output-digest JSONL.
    #[arg(long, value_name = "FILE")]
    pub raw: Option<PathBuf>,
    /// Each call quoted as one argument.
    #[arg(required = true, value_name = "CALL")]
    pub calls: Vec<String>,
}

/// Times the calls, on the roots or on fresh copies; fails when any run
/// failed, and on arguments that don't fit together.
pub fn run(args: &BenchArgs) -> Result<(), String> {
    if args.bins.len() > 2 {
        return Err("usage: one --bin, or two for A/B".into());
    }
    let Some(source) = &args.copy else {
        if args.scratch.is_some() || args.keep {
            return Err("usage: --scratch and --keep go with --copy".into());
        }
        if !(args.root.len() == 1 || args.root.len() == args.bins.len()) {
            return Err("usage: one --root, or one per --bin".into());
        }
        let roots = if args.root.len() == 1 {
            vec![args.root[0].clone(); args.bins.len()]
        } else {
            args.root.clone()
        };
        return bench(args, &roots, AS_FOUND);
    };
    let mut copies: Vec<PathBuf> = Vec::new();
    let result = (|| {
        let mut left_out = 0;
        for _ in &args.bins {
            let (copy, stores) = copy_graph(source, args.scratch.as_deref())?;
            copies.push(copy);
            left_out = stores;
        }
        println!("{}", fresh_notice(source, left_out));
        bench(args, &copies, FRESH)
    })();
    for copy in &copies {
        if args.keep {
            eprintln!("kept the copy: {}", copy.display());
        } else if let Some(fresh) = copy.parent() {
            let _ = fs::remove_dir_all(fresh);
        }
    }
    result
}

/// One timed run: elapsed milliseconds (a measurement, never a wait) and
/// what the binary printed.
fn time_call(binary: &Path, root: &Path, call: &[&str]) -> Result<(f64, Output), String> {
    let start = Instant::now();
    let out = crate::check::output(
        crate::check::command(binary)
            .arg("--root")
            .arg(root)
            .args(call)
            .stdin(Stdio::null()),
    )
    .map_err(|e| format!("{}: {e}", binary.display()))?;
    Ok((start.elapsed().as_secs_f64() * 1e3, out))
}

/// A `--raw` row's `coordination` under `--copy`: the copy holds no store
/// (F6).
const FRESH: &str = "fresh";
/// Under `--root`: the store, if any, as the root holds it.
const AS_FOUND: &str = "as found";

/// The line `--copy` prints before its table (F6): its timings are of
/// fresh coordination state, and how many store files the copy left out.
fn fresh_notice(source: &Path, left_out: usize) -> String {
    format!(
        "bench-calls --copy: fresh coordination state. The copy of {} leaves out its \
         {left_out} SQLite store file(s), since no store-owned copy exists, so these \
         timings are not of its populated store",
        source.display()
    )
}

fn bench(args: &BenchArgs, roots: &[PathBuf], coordination: &str) -> Result<(), String> {
    let sides: Vec<(&PathBuf, &PathBuf)> = args.bins.iter().zip(roots).collect();
    let runs = args.runs;
    let mut any_failed = false;
    for text in &args.calls {
        let call: Vec<&str> = text.split_whitespace().collect();
        // One warm-up run each; every timed run is checked against it.
        let mut warm = Vec::new();
        for (bin, root) in &sides {
            let (elapsed, out) = time_call(bin, root, &call)?;
            record(
                args.raw.as_deref(),
                bin,
                root,
                &call,
                "warm",
                0,
                elapsed,
                &out,
                coordination,
            )?;
            warm.push(out);
        }
        let mut times = vec![Vec::new(); sides.len()];
        let mut failed: Vec<u32> = warm
            .iter()
            .map(|o| u32::from(!o.status.success()))
            .collect();
        let mut changed = vec![0u32; sides.len()];
        for number in 1..=runs {
            for (i, (bin, root)) in sides.iter().enumerate() {
                let (elapsed, out) = time_call(bin, root, &call)?;
                record(
                    args.raw.as_deref(),
                    bin,
                    root,
                    &call,
                    "timed",
                    number,
                    elapsed,
                    &out,
                    coordination,
                )?;
                times[i].push(elapsed);
                if !out.status.success() {
                    failed[i] += 1;
                } else if out.stdout != warm[i].stdout {
                    changed[i] += 1;
                }
            }
        }
        any_failed |= failed.iter().any(|&f| f > 0);
        let mut cells: Vec<String> = sides
            .iter()
            .enumerate()
            .map(|(i, (bin, _))| {
                let name = bin
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                format!(
                    "{name} {} failed {}/{} changed {}/{runs}",
                    summary(&times[i]),
                    failed[i],
                    runs + 1,
                    changed[i]
                )
            })
            .collect();
        if sides.len() == 2 {
            let same = if warm[0].stdout == warm[1].stdout {
                "True"
            } else {
                "False"
            };
            cells.push(format!("same output: {same}"));
        }
        let head: String = text.chars().take(50).collect();
        println!("{head:<50} | {}", cells.join(" | "));
    }
    if any_failed {
        Err("a timed or warm-up run failed".into())
    } else {
        Ok(())
    }
}

/// The median and range of `times`, in whole milliseconds.
fn summary(times: &[f64]) -> String {
    let mut ordered = times.to_vec();
    ordered.sort_by(f64::total_cmp);
    match (ordered.first(), ordered.last()) {
        (Some(low), Some(high)) => {
            format!("{:.0} ms ({low:.0}-{high:.0})", ordered[ordered.len() / 2])
        }
        _ => "- ms".into(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A run's `--raw` row: timings and output identities, without retaining
/// ledger or mail bodies. Keys sorted.
#[allow(clippy::too_many_arguments)]
fn raw_row(
    binary: &Path,
    root: &Path,
    call: &[&str],
    phase: &str,
    number: u32,
    elapsed: f64,
    out: &Output,
    coordination: &str,
) -> BTreeMap<String, Value> {
    let exit = out.status.code().map_or_else(
        || {
            use std::os::unix::process::ExitStatusExt as _;
            out.status.signal().map_or(Value::Null, |s| json!(-s))
        },
        |c| json!(c),
    );
    let mut row: BTreeMap<String, Value> = [
        ("binary", json!(binary.to_string_lossy())),
        ("root", json!(root.to_string_lossy())),
        ("call", json!(call)),
        ("coordination", json!(coordination)),
        ("phase", json!(phase)),
        ("run", json!(number)),
        ("elapsed_ms", json!(elapsed)),
        ("exit", exit),
        ("stdout_bytes", json!(out.stdout.len())),
        ("stdout_sha256", json!(sha256_hex(&out.stdout))),
        ("stderr_sha256", json!(sha256_hex(&out.stderr))),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    if envelope_fields(&out.stdout, &mut row).is_none() {
        row.insert("json".into(), json!(false));
    }
    row
}

/// The envelope's identity fields, set on `row` in the order the script
/// set them; `None` (after any already set) when stdout isn't a JSON
/// object or its diagnostics can't be read.
fn envelope_fields(stdout: &[u8], row: &mut BTreeMap<String, Value>) -> Option<()> {
    let envelope: Value = serde_json::from_slice(stdout).ok()?;
    let envelope = envelope.as_object()?;
    row.insert(
        "ok".into(),
        envelope.get("ok").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "schema".into(),
        envelope.get("schema").cloned().unwrap_or(Value::Null),
    );
    if let Some(data) = envelope.get("data").and_then(Value::as_object) {
        let counts: serde_json::Map<String, Value> = data
            .iter()
            .filter_map(|(k, v)| v.as_array().map(|a| (k.clone(), json!(a.len()))))
            .collect();
        row.insert("counts".into(), Value::Object(counts));
        if let Some(count) = data.get("count").filter(|c| c.is_i64() || c.is_u64()) {
            row.insert("count".into(), count.clone());
        }
    }
    let codes = match envelope.get("diagnostics") {
        None => Vec::new(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|d| {
                d.as_object()
                    .map(|d| d.get("code").cloned().unwrap_or(Value::Null))
            })
            .collect::<Option<Vec<_>>>()?,
        // An empty string or object iterates to nothing; anything else
        // isn't a list of diagnostics.
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::Object(o)) if o.is_empty() => Vec::new(),
        Some(_) => return None,
    };
    row.insert("diagnostics".into(), Value::Array(codes));
    Some(())
}

#[allow(clippy::too_many_arguments)]
fn record(
    path: Option<&Path>,
    binary: &Path,
    root: &Path,
    call: &[&str],
    phase: &str,
    number: u32,
    elapsed: f64,
    out: &Output,
    coordination: &str,
) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    let row = raw_row(
        binary,
        root,
        call,
        phase,
        number,
        elapsed,
        out,
        coordination,
    );
    let line = serde_json::to_string(&row).map_err(|e| format!("--raw: {e}"))?;
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{line}"))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The top of the git work tree holding `folder`, read in process with
/// no git started. A layout only git could read counts as none, as the
/// script's failed `git rev-parse` did.
fn work_tree(folder: &Path) -> Option<PathBuf> {
    mdkg_git::children::without_spawn(|| mdkg_git::toplevel(folder))
        .ok()?
        .ok()
}

/// Copies the repository `source` into a fresh folder in `scratch` (by
/// default the system's temporary folder) and returns the copy's path
/// and how many SQLite store files it left out ([`sqlite_file`]: the
/// copy holds fresh coordination state, F6); refuses a copy that would
/// nest in a work tree or still reach the original.
pub fn copy_graph(source: &Path, scratch: Option<&Path>) -> Result<(PathBuf, usize), String> {
    let source = fs::canonicalize(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let git = source.join(".git");
    let own_git = fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir());
    if !own_git {
        return Err(format!(
            "{} has no git folder of its own (a linked worktree's copy would still use the \
             original's git folder and coordinator store); copy a clone instead",
            source.display()
        ));
    }
    let scratch = scratch.map_or_else(std::env::temp_dir, Path::to_path_buf);
    let scratch = fs::canonicalize(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
    if scratch.starts_with(&source) {
        return Err(format!(
            "the scratch folder {} is inside {}; use a folder outside it",
            scratch.display(),
            source.display()
        ));
    }
    if let Some(top) = work_tree(&scratch) {
        return Err(format!(
            "the scratch folder {} is inside the git work tree {}, where a copied repository is \
             a nested one; use a folder outside every work tree (--scratch)",
            scratch.display(),
            top.display()
        ));
    }
    let fresh = fresh_folder(&scratch)?;
    let copy = fresh.join(source.file_name().unwrap_or_default());
    let mut left_out = 0;
    let made = copy_tree(&source, &copy, &mut left_out).and_then(|()| match link_out_of(&copy) {
        None => Ok(()),
        Some((link, target)) => Err(format!(
            "{} is a link to {}, outside the repository: a copy would still reach it (a \
             coordinator folder or store behind a link would be the live one); copy a \
             repository whose links all stay inside it",
            source
                .join(link.strip_prefix(&copy).unwrap_or(&link))
                .display(),
            target.display()
        )),
    });
    if let Err(e) = made {
        let _ = fs::remove_dir_all(&fresh);
        return Err(e);
    }
    Ok((copy, left_out))
}

/// A new private folder `bench-calls-…` in `scratch`, never an existing
/// one.
fn fresh_folder(scratch: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt as _;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    for attempt in 0..100u32 {
        let path = scratch.join(format!(
            "bench-calls-{}-{stamp:x}-{attempt}",
            std::process::id()
        ));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Err(format!("{}: no fresh folder name", scratch.display()))
}

/// A SQLite store (`*.sqlite`) or one of its log, shared-memory or
/// journal files: none is copied. A store is read only through
/// mdkg-coord-sqlite's guarded opens, which offer no copy to another
/// place, so the copy has no store at all (a zero-byte one included)
/// rather than one opened here.
fn sqlite_file(name: &str) -> bool {
    name.ends_with(".sqlite")
        || ["-wal", "-shm", "-journal"].iter().any(|tail| {
            name.strip_suffix(tail)
                .is_some_and(|store| store.ends_with(".sqlite"))
        })
}

/// `source` copied to `dest`: links as links, files with their
/// permissions and times, folders with theirs, and no SQLite store
/// ([`sqlite_file`]), each counted in `left_out`.
fn copy_tree(source: &Path, dest: &Path, left_out: &mut usize) -> Result<(), String> {
    let at = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let meta = fs::metadata(source).map_err(|e| at(source, e))?;
    fs::create_dir(dest).map_err(|e| at(dest, e))?;
    let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    for entry in fs::read_dir(source).map_err(|e| at(source, e))? {
        let entry = entry.map_err(|e| at(source, e))?;
        let kind = entry.file_type().map_err(|e| at(&entry.path(), e))?;
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
            kind,
        ));
    }
    for (name, from, kind) in &entries {
        if !kind.is_dir() && sqlite_file(name) {
            *left_out += 1;
            continue;
        }
        let to = dest.join(name);
        if kind.is_symlink() {
            let target = fs::read_link(from).map_err(|e| at(from, e))?;
            std::os::unix::fs::symlink(&target, &to).map_err(|e| at(&to, e))?;
        } else if kind.is_dir() {
            copy_tree(from, &to, left_out)?;
        } else if !kind.is_file() {
            return Err(format!("{}: not a file, folder or link", from.display()));
        } else {
            fs::copy(from, &to).map_err(|e| at(from, e))?;
            keep_times(from, &to)?;
        }
    }
    fs::set_permissions(dest, meta.permissions()).map_err(|e| at(dest, e))?;
    keep_times(source, dest)
}

/// `to` gets `from`'s access and modification times.
fn keep_times(from: &Path, to: &Path) -> Result<(), String> {
    let meta = fs::metadata(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let times = fs::FileTimes::new()
        .set_accessed(
            meta.accessed()
                .map_err(|e| format!("{}: {e}", from.display()))?,
        )
        .set_modified(
            meta.modified()
                .map_err(|e| format!("{}: {e}", from.display()))?,
        );
    fs::File::open(to)
        .and_then(|f| f.set_times(times))
        .map_err(|e| format!("{}: {e}", to.display()))
}

/// Where a link leads: its full resolution, or, for one that leads
/// nowhere, its target joined to its folder as far as that resolves.
fn realpath(link: &Path) -> PathBuf {
    if let Ok(found) = fs::canonicalize(link) {
        return found;
    }
    let parent = link.parent().unwrap_or(Path::new("/"));
    let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let target = fs::read_link(link).unwrap_or_default();
    let mut out = PathBuf::new();
    for part in parent.join(target).components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The first link in `copy` (its git folder included) that resolves
/// outside it, with where it leads: links are copied as links, so an
/// absolute one, or a relative one that climbs out, still reaches the
/// original's files.
fn link_out_of(copy: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut todo = vec![copy.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(&folder).ok()?.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                let target = realpath(&path);
                if !target.starts_with(copy) {
                    return Some((path, target));
                }
            } else if kind.is_dir() {
                todo.push(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: BenchArgs,
    }

    fn parse(argv: &[&str]) -> Result<BenchArgs, clap::Error> {
        Cli::try_parse_from(std::iter::once("bench-calls").chain(argv.iter().copied()))
            .map(|c| c.args)
    }

    fn main(argv: &[&str]) -> Result<(), String> {
        run(&parse(argv).map_err(|e| e.to_string())?)
    }

    /// A fresh folder for one test, canonical.
    fn base(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtask-bench-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    /// A repository git (and mdkg-git's in-process discovery) takes as
    /// one: a git folder with HEAD, objects, refs and a config.
    fn repo(dir: &Path) {
        let git = dir.join(".git");
        fs::create_dir_all(git.join("objects")).unwrap();
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .unwrap();
    }

    fn listing(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    const ECHO: &str = "/bin/echo";

    /// F5: the copy holds no SQLite store or sidecar (a zero-byte store
    /// included): stores are read only through mdkg-coord-sqlite's guarded
    /// opens, never here. F6: it counts what it left out, which the fresh
    /// state notice names.
    #[test]
    fn a_copy_leaves_every_store_out_and_nests_in_no_work_tree() {
        let base = base("copy");
        let source = base.join("repo");
        repo(&source);
        fs::write(source.join("graph.md"), "a node\n").unwrap();
        let mdkg = source.join(".git/mdkg");
        fs::create_dir(&mdkg).unwrap();
        for name in [
            "coord.sqlite",
            "coord.sqlite-wal",
            "coord.sqlite-shm",
            "mail.sqlite-journal",
        ] {
            fs::write(mdkg.join(name), b"not copied").unwrap();
        }
        fs::write(mdkg.join("empty.sqlite"), b"").unwrap();
        fs::write(mdkg.join("notes.sqlite.txt"), b"kept").unwrap();

        // The default scratch is the temporary folder, outside every work tree.
        let (copy, left_out) = copy_graph(&source, None).unwrap();
        assert_eq!(left_out, 5, "five store files, the empty one included");
        let fresh = copy.parent().unwrap().to_path_buf();
        assert_eq!(
            fresh.parent().unwrap(),
            fs::canonicalize(std::env::temp_dir()).unwrap()
        );
        assert_eq!(work_tree(&fresh), None);
        assert_eq!(
            fs::read_to_string(copy.join("graph.md")).unwrap(),
            "a node\n"
        );
        let copied: Vec<String> = fs::read_dir(copy.join(".git/mdkg"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(copied, ["notes.sqlite.txt"]);
        assert_eq!(
            work_tree(&copy),
            Some(copy.clone()),
            "a repository of its own"
        );
        fs::remove_dir_all(fresh).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn copies_nesting_in_a_work_tree_or_the_source_are_refused() {
        let base = base("refused");
        let source = base.join("repo");
        repo(&source);
        let other = base.join("other");
        repo(&other);
        let inside = other.join("target");
        fs::create_dir(&inside).unwrap();
        fs::create_dir(source.join("target")).unwrap();
        for (scratch, says) in [
            (inside.clone(), "inside the git work tree"),
            (source.join("target"), "is inside"),
            (source.join(".git"), "is inside"),
        ] {
            let refused = copy_graph(&source, Some(&scratch)).unwrap_err();
            assert!(refused.contains(says), "{refused}");
        }
        assert!(
            listing(&inside).is_empty(),
            "nothing made in a refused scratch"
        );
        let linked = base.join("linked");
        fs::create_dir(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}/.git/worktrees/linked\n", source.display()),
        )
        .unwrap();
        let refused = copy_graph(&linked, Some(&base)).unwrap_err();
        assert!(refused.contains("no git folder of its own"), "{refused}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn links_must_stay_inside_the_repository() {
        let base = base("links");
        let source = base.join("repo");
        repo(&source);
        fs::write(source.join("graph.md"), "a node\n").unwrap();
        fs::create_dir(source.join(".git/mdkg")).unwrap();
        fs::create_dir(source.join("notes")).unwrap();
        std::os::unix::fs::symlink("../graph.md", source.join("notes/in")).unwrap();
        let (copy, _) = copy_graph(&source, None).unwrap();
        assert_eq!(
            fs::canonicalize(copy.join("notes/in")).unwrap(),
            copy.join("graph.md")
        );
        fs::remove_dir_all(copy.parent().unwrap()).unwrap();
        let outside_store = base.join("live-coordinator");
        fs::create_dir(&outside_store).unwrap();
        let refusals = base.join("refusals");
        fs::create_dir(&refusals).unwrap();
        for (link, target) in [
            (source.join(".git/coordinator"), outside_store.clone()),
            (source.join(".git/coordinator"), source.join(".git/mdkg")),
            (
                source.join("notes/up"),
                PathBuf::from("../../live-coordinator"),
            ),
        ] {
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let refused = copy_graph(&source, Some(&refusals)).unwrap_err();
            assert!(refused.contains("outside the repository"), "{refused}");
            assert!(listing(&refusals).is_empty(), "a refused copy is removed");
            fs::remove_file(&link).unwrap();
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn calls_run_in_copies_that_go_afterwards() {
        let base = base("e2e");
        let source = base.join("repo");
        repo(&source);
        fs::write(source.join("graph.md"), "a node\n").unwrap();
        let scratch = base.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let (src, scr) = (source.to_str().unwrap(), scratch.to_str().unwrap());
        main(&[
            "--copy",
            src,
            "--scratch",
            scr,
            "--bin",
            ECHO,
            "--runs",
            "1",
            "x",
        ])
        .unwrap();
        assert!(listing(&scratch).is_empty(), "the copy is removed");
        // A/B: each binary times a copy of its own, and --raw records which.
        let raw = base.join("raw.jsonl");
        main(&[
            "--copy",
            src,
            "--scratch",
            scr,
            "--bin",
            ECHO,
            "--bin",
            ECHO,
            "--runs",
            "2",
            "--raw",
            raw.to_str().unwrap(),
            "x",
        ])
        .unwrap();
        let rows: Vec<Value> = fs::read_to_string(&raw)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 6);
        let phases: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r["phase"].as_str().unwrap()).collect();
        assert_eq!(phases, ["timed", "warm"].into());
        let roots: std::collections::BTreeSet<&str> =
            rows.iter().map(|r| r["root"].as_str().unwrap()).collect();
        assert_eq!(roots.len(), 2);
        for root in roots {
            assert_eq!(Path::new(root).parent().unwrap().parent().unwrap(), scratch);
        }
        for r in &rows {
            assert_eq!(r["coordination"], "fresh", "{r}");
            assert_eq!(r["exit"], 0, "{r}");
            assert_eq!(r["json"], false, "{r}");
        }
        assert!(listing(&scratch).is_empty(), "both copies are removed");
        // --root, once or once per binary, with no copy made: its rows
        // time the store as the root holds it.
        let raw_root = base.join("raw-root.jsonl");
        let raw_root_arg = raw_root.to_str().unwrap();
        main(&[
            "--root",
            src,
            "--bin",
            ECHO,
            "--runs",
            "1",
            "--raw",
            raw_root_arg,
            "x",
        ])
        .unwrap();
        for line in fs::read_to_string(&raw_root).unwrap().lines() {
            let row: Value = serde_json::from_str(line).unwrap();
            assert_eq!(row["coordination"], "as found", "{row}");
        }
        // F6: a copy's output names its fresh coordination state.
        let notice = fresh_notice(&source, 3);
        assert!(
            notice.starts_with("bench-calls --copy: fresh coordination state."),
            "{notice}"
        );
        assert!(
            notice.contains("leaves out its 3 SQLite store file(s)"),
            "{notice}"
        );
        let b = base.to_str().unwrap();
        main(&[
            "--root", src, "--root", b, "--bin", ECHO, "--bin", ECHO, "--runs", "1", "x",
        ])
        .unwrap();
        main(&[
            "--copy",
            src,
            "--scratch",
            scr,
            "--keep",
            "--bin",
            ECHO,
            "--runs",
            "1",
            "x",
        ])
        .unwrap();
        let kept = listing(&scratch);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].join("repo/graph.md").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn arguments_that_dont_fit_are_refused() {
        for argv in [
            &["--bin", ECHO, "x"][..],
            &["--root", "a", "--copy", "b", "--bin", ECHO, "x"],
            &["--root", "a", "--bin", ECHO, "--runs", "0", "x"],
            &["--root", "a", "--bin", ECHO],
            &["--root", "a", "x"],
        ] {
            assert!(parse(argv).is_err(), "{argv:?}");
        }
        let usage = |argv: &[&str]| main(argv).unwrap_err();
        assert!(
            usage(&["--root", "a", "--bin", "b", "--bin", "c", "--bin", "d", "x"])
                .contains("one --bin, or two")
        );
        assert!(
            usage(&["--root", "a", "--root", "b", "--bin", ECHO, "x"])
                .contains("one --root, or one per --bin")
        );
        for extra in [&["--scratch", "s"][..], &["--keep"]] {
            let argv = [&["--root", "a", "--bin", ECHO], extra, &["x"]].concat();
            assert!(usage(&argv).contains("go with --copy"), "{argv:?}");
        }
        let args = parse(&["--root", "a", "--bin", ECHO, "--", "list --json", "show x"]).unwrap();
        assert_eq!(args.calls, ["list --json", "show x"]);
        assert_eq!(args.runs, 5);
    }

    #[test]
    fn a_failed_run_fails_the_bench() {
        let base = base("fail");
        let r = base.to_str().unwrap();
        let err = main(&["--root", r, "--bin", "/usr/bin/false", "--runs", "1", "x"]).unwrap_err();
        assert!(err.contains("failed"), "{err}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn raw_rows_read_the_envelope() {
        use std::os::unix::process::ExitStatusExt as _;
        let out = |stdout: &str| Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        let row = |stdout: &str| {
            raw_row(
                Path::new("/b/mdkg"),
                Path::new("/g"),
                &["list"],
                "warm",
                0,
                1.5,
                &out(stdout),
                FRESH,
            )
        };
        let r = row(
            r#"{"ok":true,"schema":"s","data":{"items":[1,2],"count":2,"x":"y"},"diagnostics":[{"code":"c.one"},{}]}"#,
        );
        assert_eq!(r["ok"], true);
        assert_eq!(r["schema"], "s");
        assert_eq!(r["coordination"], "fresh");
        assert_eq!(r["counts"], json!({"items": 2}));
        assert_eq!(r["count"], 2);
        assert_eq!(r["diagnostics"], json!(["c.one", null]));
        assert_eq!(r["stdout_sha256"], sha256_hex(out(r#"{"ok":true,"schema":"s","data":{"items":[1,2],"count":2,"x":"y"},"diagnostics":[{"code":"c.one"},{}]}"#).stdout.as_slice()));
        assert!(!r.contains_key("json"));
        assert_eq!(row("x\n")["json"], false);
        assert_eq!(row("[1]")["json"], false);
        let bad = row(r#"{"ok":false,"diagnostics":3}"#);
        assert_eq!(
            (bad["ok"].clone(), bad["json"].clone()),
            (json!(false), json!(false))
        );
        let keys: Vec<&String> = r.keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "keys sorted");
        assert_eq!(summary(&[3.0, 1.0, 2.0]), "2 ms (1-3)");
    }
}
