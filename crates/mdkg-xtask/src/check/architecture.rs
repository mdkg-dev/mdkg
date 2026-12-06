use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use mdkg_api::guard::{CargoMetadata, ClippyScope, GuardData};

use super::{Ctx, Failure, Result, capture};

/// Run just the architecture guard, using the same inputs as `xtask check`.
pub fn guard_only(root: &Path) -> Result<()> {
    let ctx = Ctx::for_checkout(root)?;
    guard(&ctx, None, &metadata(&ctx)?)
}

pub(crate) fn metadata(ctx: &Ctx) -> Result<Vec<u8>> {
    capture(&mut ctx.cargo(&["metadata", "--no-deps", "--format-version", "1", "--locked"]))
}

/// Run the guard with the same metadata the caller uses to select packages.
pub(crate) fn guard(ctx: &Ctx, base: Option<&str>, metadata: &[u8]) -> Result<()> {
    let report = guard_report(ctx, base, metadata)?;
    print_guard(&report);
    Ok(())
}

/// The architecture guard, in process, against the base when one is given.
pub(super) fn guard_report(
    ctx: &Ctx,
    base: Option<&str>,
    metadata: &[u8],
) -> Result<mdkg_api::Report<GuardData>> {
    let file = PrivateFile::write(&ctx.root, metadata)?;
    let request = mdkg_api::guard::GuardRequest {
        cargo_metadata: Some(file.rel.clone()),
        base: base.map(str::to_owned),
        ..Default::default()
    };
    let report = mdkg_api::guard::check_repository(&ctx.root, &request);
    if report.failure.is_some() {
        print_guard(&report);
        return Err(Failure::Gate("the architecture guard failed".into()));
    }
    Ok(report)
}

pub(super) fn print_guard(report: &mdkg_api::Report<GuardData>) {
    if let Some(data) = &report.data {
        for check in &data.checks {
            let counts = check
                .counts
                .iter()
                .map(|(lint, n)| format!("{lint}={n}"))
                .collect::<Vec<_>>();
            let counts = if counts.is_empty() {
                String::new()
            } else {
                format!(": {}", counts.join(", "))
            };
            println!(
                "{}: {} ({}){counts}",
                check.name,
                check.status.replace('_', " "),
                check.baseline
            );
        }
        println!("{} violation(s)", data.violations);
    }
    for d in &report.diagnostics {
        let place = match (&d.path, d.line) {
            (Some(path), Some(line)) => format!("{path}:{line}: "),
            (Some(path), None) => format!("{path}: "),
            _ => String::new(),
        };
        eprintln!("{place}{}", d.message);
    }
}

/// Rustc flags for the product Clippy pass: deny warnings, keep File lock
/// expectations on the all-targets pass, and force-warn disallowed methods plus
/// any report-only lints configured in `guard/clippy-lints.toml` so
/// `clippy-lints` is measured from the same single Clippy pass.
pub(super) fn product_clippy_rustc_args(report_lints: &[String]) -> Vec<String> {
    let mut args = vec![
        "-D".to_owned(),
        "warnings".to_owned(),
        // The all-targets profile checks File lock expectations.
        "-A".to_owned(),
        "unfulfilled_lint_expectations".to_owned(),
        "--force-warn".to_owned(),
        "clippy::disallowed_methods".to_owned(),
    ];
    for lint in report_lints {
        if lint != "clippy::disallowed_methods" {
            args.push("--force-warn".to_owned());
            args.push(lint.clone());
        }
    }
    args
}

#[derive(serde::Deserialize)]
pub(crate) struct ProductMetadata {
    #[serde(flatten)]
    guard: CargoMetadata,
    #[serde(default)]
    pub(super) target_directory: Option<PathBuf>,
}

pub(crate) const PRODUCT_TARGETS: &[&str] = &["--lib", "--bins"];

/// Complete the pre-build guard result with the primary product pass.
pub(super) fn finish_clippy_lints(
    lints: &[String],
    report: &mut mdkg_api::Report<GuardData>,
    messages: &str,
) -> Result<()> {
    let Some(check) = report
        .data
        .as_mut()
        .and_then(|data| data.checks.iter_mut().find(|c| c.name == "clippy-lints"))
    else {
        return Ok(());
    };
    check.counts = mdkg_api::guard::measured_clippy_lints(lints, messages)
        .map_err(|e| format!("clippy-lints: {e}"))?;
    check.status = "passed".to_owned();
    report.diagnostics.retain(|d| {
        d.code != mdkg_api::Code::GuardNotMeasured || d.path.as_ref() != Some(&check.baseline)
    });
    Ok(())
}

/// Keep the workspace's all-targets Clippy policy for File locks. The
/// product profile measures the target-scoped methods for the guard and feeds
/// the same JSON messages into `clippy-lints` with zero extra Clippy passes.
pub(crate) fn product_clippy<S: AsRef<OsStr>>(
    ctx: &Ctx,
    packages: &[S],
    targets: &[&str],
    metadata: &ProductMetadata,
    scope: ClippyScope<'_>,
    report: Option<&mut mdkg_api::Report<GuardData>>,
) -> Result<()> {
    let measure_lints = report.is_some() && !matches!(scope, ClippyScope::AdditionalFeatures);
    let report_lints = if measure_lints {
        mdkg_api::guard::clippy_lint_names(&ctx.root).map_err(|e| format!("clippy-lints: {e}"))?
    } else {
        Vec::new()
    };
    let rustc_args = product_clippy_rustc_args(&report_lints);
    let mut cargo = ctx.cargo(&["clippy"]);
    let output = cargo
        .args(packages)
        .args(targets)
        .args(["--locked", "--message-format=json", "--quiet", "--"])
        .args(&rustc_args)
        .env("CLIPPY_CONF_DIR", ctx.root.join("guard/product-clippy"))
        .env(
            "CARGO_TARGET_DIR",
            metadata
                .target_directory
                .as_deref()
                .map_or_else(|| ctx.root.join("target"), Path::to_path_buf)
                .join("product-clippy"),
        )
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("product Clippy: {e}"))?;
    let messages =
        std::str::from_utf8(&output.stdout).map_err(|e| format!("product Clippy: {e}"))?;
    if !output.status.success() {
        for line in messages.lines() {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                && event["message"]["level"] == "error"
                && let Some(text) = event["message"]["rendered"].as_str()
            {
                eprint!("{text}");
            }
        }
        return Err(Failure::Gate("product Clippy failed".to_owned()));
    }
    let violations =
        mdkg_api::guard::check_product_clippy(&ctx.root, &metadata.guard, messages, scope)
            .map_err(|e| format!("product Clippy: {e}"))?;
    for violation in &violations {
        let path = violation.path.as_deref().unwrap_or_default();
        let line = violation
            .line
            .map(|line| format!(":{line}"))
            .unwrap_or_default();
        eprintln!("{path}{line}: {}", violation.message);
    }
    if !violations.is_empty() {
        return Err(Failure::Gate(
            "product Clippy call allowances failed".to_owned(),
        ));
    }
    if measure_lints && let Some(report) = report {
        finish_clippy_lints(&report_lints, report, messages)?;
    }
    Ok(())
}

/// The guard's metadata input: a new file under `target/xtask/`, reached
/// from the checkout through no-follow opens and made exclusively (never
/// an existing file or a link), so a link planted on the way can't send
/// the write outside the checkout. Removed on drop.
#[derive(Debug)]
pub(super) struct PrivateFile {
    folder: std::os::fd::OwnedFd,
    name: String,
    /// Its path from the checkout's top.
    pub(super) rel: String,
}

impl PrivateFile {
    pub(super) fn write(root: &Path, bytes: &[u8]) -> Result<PrivateFile> {
        use rustix::fs::{CWD, Mode, OFlags};
        use std::io::Write as _;
        let refuse = |e: rustix::io::Errno| {
            Failure::Gate(format!(
                "{}/target/xtask: {e} (a link or a non-folder there is refused)",
                root.display()
            ))
        };
        let folder_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut folder =
            rustix::fs::openat(CWD, root, folder_flags, Mode::empty()).map_err(refuse)?;
        for part in ["target", "xtask"] {
            match rustix::fs::mkdirat(&folder, part, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(refuse(e)),
            }
            folder =
                rustix::fs::openat(&folder, part, folder_flags, Mode::empty()).map_err(refuse)?;
        }
        let file_flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        // Concurrent runners in different PID namespaces can share the same PID.
        for attempt in 0..128 {
            let name = format!("cargo-metadata.{}.{attempt}.json", std::process::id());
            let fd = match rustix::fs::openat(
                &folder,
                name.as_str(),
                file_flags,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::EXIST) => continue,
                Err(error) => return Err(refuse(error)),
            };
            let made = PrivateFile {
                folder,
                rel: format!("target/xtask/{name}"),
                name,
            };
            std::fs::File::from(fd)
                .write_all(bytes)
                .map_err(|e| Failure::Gate(format!("{}: {e}", made.rel)))?;
            return Ok(made);
        }
        Err("could not reserve private cargo metadata file"
            .to_owned()
            .into())
    }
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        let _ = rustix::fs::unlinkat(
            &self.folder,
            self.name.as_str(),
            rustix::fs::AtFlags::empty(),
        );
    }
}
