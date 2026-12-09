use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::{Ctx, Failure, Result, run, step};
use crate::env;

/// Run the release scanner on the committed export, then the private leak
/// check over that export, tree only. Which of the three private
/// export tools HEAD holds picks the mode ([`crate::leaks::export_mode`]):
/// a public source checkout has none, the private one all three, and any
/// other set fails. This step runs before any build (lock, fmt, clippy
/// come later), so it builds no `mdkg`: the built binary's MCP corpus is
/// scanned in the test phase, after the locked test builds
/// ([`scan_built_mdkg`]), with the rules this returns.
pub(super) fn check_public_export(ctx: &Ctx) -> Result<Option<crate::leaks::Rules>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read as _;

    let [exporter, policy, rules] = crate::leaks::EXPORT_TOOLS;
    let repo = mdkg_git::source::SourceRepo::at_checkout_root(&ctx.root)
        .map_err(|e| format!("open the checkout: {e}"))?;
    let head = repo
        .head_commit()
        .map_err(|e| format!("read HEAD: {e}"))?
        .ok_or_else(|| Failure::Gate("HEAD names no commit".into()))?;
    let scripts = mdkg_git::history::blobs_under(&ctx.root, &head, "scripts")
        .map_err(|e| format!("list the export tools at {head}: {e}"))?
        .ok_or_else(|| Failure::Gate("can't list the export tools at HEAD".into()))?;
    let has = |path: &str| scripts.iter().any(|blob| blob.path == path.as_bytes());
    let mode =
        crate::leaks::export_mode(has(exporter), has(policy), has(rules)).map_err(Failure::Gate)?;
    if mode == crate::leaks::ExportMode::Public {
        return Ok(None);
    }
    let committed = |path: &str| {
        repo.read_regular_file(&head, path, crate::leaks::tree::MAX_FILE as u64)
            .map_err(|e| format!("{path} at {head}: {e}"))?
            .ok_or_else(|| format!("{path} at {head} is not a regular file"))
    };
    let committed_exporter = committed(exporter)?;
    let dir = rustix::fs::open(
        ctx.root.join("scripts"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open scripts: {e}"))?;
    let mut working = Vec::new();
    mdkg_session::install::at::open_file(&dir, OsStr::new("export-public.sh"))
        .and_then(|file| {
            file.take(committed_exporter.len() as u64 + 1)
                .read_to_end(&mut working)
        })
        .map_err(|e| format!("open working-tree {exporter}: {e}"))?;
    if working != committed_exporter {
        return Err(Failure::Gate(format!(
            "working-tree {exporter} differs from {head}"
        )));
    }
    let expected = crate::export::shipped(&ctx.root, &head)?.shipped;
    let (rules, _) =
        crate::leaks::parse_bytes(rules, &committed(rules)?).map_err(|e| e.to_string())?;
    step("public export of HEAD");
    let tmp =
        env::PrivateTmp::in_temp_dir().map_err(|e| format!("create public export folder: {e}"))?;
    let out = tmp.path.join("export");
    // Run the verified bytes from a private copy. The original path is
    // the script's $0, which it uses to find the source checkout.
    let checked = tmp.path.join("export-public.sh");
    std::fs::write(&checked, working).map_err(|e| format!("copy verified exporter: {e}"))?;
    let mut export = ctx.child("/bin/bash");
    export
        .env_remove("BASH_ENV")
        .env_remove("MDKG_EXPORT_XTASK_ROOT")
        .args(["--noprofile", "--norc", "-c", "source \"$@\""])
        .arg(ctx.root.join(exporter))
        .arg(checked)
        .arg("--rev")
        .arg(&head)
        .arg(&out);
    run(export)?;
    step("public export policy and private leak check (tree only)");
    crate::export::scan::check(&out, Some(&rules.fixtures))?;
    let actual = crate::leaks::scan_folder_strict(&rules, &out).map_err(|e| e.to_string())?;
    if actual != expected {
        return Err(Failure::Gate(format!(
            "export inventory differs from policy at {head}: {} missing, {} unexpected files",
            expected.difference(&actual).count(),
            actual.difference(&expected).count(),
        )));
    }
    Ok(Some(rules))
}

/// The private checkout's MCP corpus check, in the test phase: builds the
/// workspace's `mdkg` (`--locked`; the selected tests usually built it
/// already), finds the executable cargo reports, and scans its
/// `initialize` and `tools/list` answers with the rules HEAD holds (the
/// ones the export was scanned with).
pub(super) fn scan_built_mdkg(
    ctx: &Ctx,
    build: impl FnOnce(&mut Command) -> Result<Vec<u8>>,
    scan: impl FnOnce(&Path, &OsStr, Duration) -> Result<(), crate::leaks::LeakError>,
) -> Result<()> {
    step("private leak check of the built mdkg's MCP corpus");
    let json = build(&mut ctx.cargo(&[
        "build",
        "--locked",
        "--quiet",
        "-p",
        "mdkg",
        "--message-format=json",
    ]))?;
    let bin = built_executable(&json, "mdkg")
        .ok_or_else(|| Failure::Gate("cargo build -p mdkg reported no mdkg executable".into()))?;
    scan(&bin, &ctx.path, ctx.probe_timeout).map_err(|e| Failure::Gate(e.to_string()))
}

/// The executable of the bin target `name` in cargo's JSON messages.
pub(super) fn built_executable(json: &[u8], name: &str) -> Option<PathBuf> {
    String::from_utf8_lossy(json)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == name)
        .filter(|m| {
            m["target"]["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"))
        })
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
}
