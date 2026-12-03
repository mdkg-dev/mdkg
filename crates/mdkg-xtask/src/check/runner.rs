//! Build the host runner before either test entry starts preparing test binaries.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::{Ctx, Result, run};
use crate::env::{RUNNER, runner_chain};

/// A separate executable per invocation survives later Cargo relinks.
/// The path has no whitespace because Cargo splits runner environment settings.
#[derive(Debug)]
pub(super) struct PrivateRunner {
    dir: PathBuf,
}

impl PrivateRunner {
    fn stage(checkout: &str, artifact: &Path) -> Result<Self> {
        let private =
            Self::create(checkout).map_err(|e| format!("create private runner folder: {e}"))?;
        fs::copy(artifact, private.dir.join(RUNNER))
            .map_err(|e| format!("copy checkout runner {}: {e}", artifact.display()))?;
        Ok(private)
    }

    fn create(checkout: &str) -> io::Result<Self> {
        for n in 0..128 {
            let dir = PathBuf::from(format!(
                "/tmp/mdkg-runner-{checkout}-{}-{n}",
                std::process::id()
            ));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not reserve a private runner directory",
        ))
    }
}

impl Drop for PrivateRunner {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.dir) {
            eprintln!(
                "remove private first-launch runner {}: {e}",
                self.dir.display()
            );
        }
    }
}

impl Ctx {
    pub(super) fn prepare_runner(&mut self) -> Result<()> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        let meta =
            fs::metadata(&self.root).map_err(|e| format!("identify checkout for runner: {e}"))?;
        let checkout = format!("{:x}-{:x}", meta.dev(), meta.ino());
        // Keep even the source of the copy checkout-specific if workers share a target dir.
        let target = super::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.join("target"))
            .join("xtask-runner")
            .join(&checkout);
        let host = format!("{}-apple-darwin", std::env::consts::ARCH);
        let output = crate::check::output(
            self.cargo(&[
                "build",
                "--locked",
                "-p",
                RUNNER,
                "--bin",
                RUNNER,
                "--message-format=json",
                "--target",
                &host,
            ])
            .arg("--target-dir")
            .arg(target)
            .stderr(Stdio::inherit()),
        )
        .map_err(|e| format!("build checkout runner: {e}"))?;
        let manifest = self.root.join("crates/mdkg-first-launch/Cargo.toml");
        let artifact = runner_artifact(&output.stdout, &manifest, &mut io::stderr().lock());
        if !output.status.success() {
            return Err(format!("build checkout runner: {}", output.status).into());
        }
        let private = PrivateRunner::stage(&checkout, &artifact?)?;
        let executable = private.dir.join(RUNNER);
        let mut warm = self.child(&executable);
        warm.arg("--protocol").stdout(Stdio::null());
        run(warm)?;
        let setting = executable
            .to_str()
            .ok_or_else(|| format!("invalid runner path: {}", executable.display()))?;
        self.chain = runner_chain(cfg!(target_arch = "x86_64"), &self.chain, setting);
        self.runner = Some(private);
        Ok(())
    }
}

fn runner_artifact(
    messages: &[u8],
    manifest: &Path,
    diagnostics: &mut impl io::Write,
) -> Result<PathBuf> {
    let mut artifact = None;
    for line in messages
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let msg: serde_json::Value =
            serde_json::from_slice(line).map_err(|e| format!("read Cargo runner message: {e}"))?;
        match msg["reason"].as_str() {
            Some("compiler-message") => {
                if let Some(rendered) = msg["message"]["rendered"].as_str() {
                    diagnostics
                        .write_all(rendered.as_bytes())
                        .map_err(|e| format!("write Cargo diagnostic: {e}"))?;
                }
            }
            Some("compiler-artifact")
                if msg["target"]["name"] == RUNNER
                    && msg["target"]["kind"]
                        .as_array()
                        .is_some_and(|k| k.iter().any(|v| v == "bin"))
                    && msg["manifest_path"].as_str().map(Path::new) == Some(manifest) =>
            {
                let path = msg["executable"]
                    .as_str()
                    .map(Path::new)
                    .filter(|p| p.is_absolute())
                    .ok_or("Cargo reported no absolute checkout runner executable".to_string())?;
                if artifact.replace(path.to_owned()).is_some() {
                    return Err("Cargo reported multiple checkout runner executables"
                        .to_string()
                        .into());
                }
            }
            _ => {}
        }
    }
    artifact.ok_or_else(|| {
        "Cargo did not report the checkout runner executable"
            .to_string()
            .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_copy_survives_a_relink_and_is_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = crate::env::LinkedTmp::new().unwrap();
        let original = tmp.linked.join("a target with spaces");
        fs::write(&original, b"checkout runner").unwrap();
        let private = PrivateRunner::stage("fixture", &original).unwrap();
        let copy = private.dir.join(RUNNER);
        assert_eq!(
            fs::metadata(&private.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(&original, b"next build").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"checkout runner");
        drop(private);
        assert!(!copy.exists());
    }

    #[test]
    fn selects_checkout_host_binary_and_preserves_diagnostics() {
        let manifest = Path::new("/tree with spaces/crates/mdkg-first-launch/Cargo.toml");
        let artifact = serde_json::json!({"reason":"compiler-artifact", "manifest_path":manifest, "target":{"kind":["bin"],"name":RUNNER}, "executable":"/custom target/runner"});
        let mut dep = artifact.clone();
        dep["manifest_path"] = "/other/Cargo.toml".into();
        let mut lib = artifact.clone();
        lib["target"]["kind"] = serde_json::json!(["lib"]);
        let diagnostic =
            serde_json::json!({"reason":"compiler-message","message":{"rendered":"type error\n"}});
        let messages = format!("{dep}\n{lib}\n{diagnostic}\n{artifact}\n");
        let mut rendered = Vec::new();
        assert_eq!(
            runner_artifact(messages.as_bytes(), manifest, &mut rendered).unwrap(),
            Path::new("/custom target/runner")
        );
        assert_eq!(rendered, b"type error\n");
        for bad in [
            lib.to_string(),
            format!("{artifact}\n{artifact}"),
            "broken json".into(),
        ] {
            assert!(runner_artifact(bad.as_bytes(), manifest, &mut Vec::new()).is_err());
        }
    }
}
