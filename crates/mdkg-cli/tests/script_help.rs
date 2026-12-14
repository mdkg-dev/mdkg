//! The developer scripts can print help without their normal prerequisites.

use std::path::Path;
use std::process::Command;

#[test]
fn developer_scripts_print_help_without_cargo() {
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (interpreter, script, usage) in [
        (
            "bash",
            "scripts/commands-doc.sh",
            "Usage: scripts/commands-doc.sh",
        ),
        (
            "node",
            "scripts/check-opencode-plugin.mjs",
            "Usage: node scripts/check-opencode-plugin.mjs",
        ),
        (
            "node",
            "scripts/check-opencode-safety.mjs",
            "Usage: node scripts/check-opencode-safety.mjs",
        ),
    ] {
        // Find the interpreter before taking every executable off PATH.
        let found = Command::new("/bin/sh")
            .env_remove("ENV")
            .env_remove("BASH_ENV")
            .args(["-c", "command -v \"$1\"", "sh", interpreter])
            .output()
            .expect("run sh");
        if interpreter == "node" && !found.status.success() {
            eprintln!("skipping {script} help checks: node was not found on PATH");
            continue;
        }
        assert!(found.status.success(), "{interpreter} is required");
        let executable = String::from_utf8(found.stdout).expect("interpreter path");
        for flag in ["-h", "--help"] {
            let out = Command::new(executable.trim())
                .env_clear()
                .env("PATH", "/dev/null")
                .arg(top.join(script))
                .arg(flag)
                .output()
                .expect("run script help");
            assert!(
                out.status.success(),
                "{script} {flag}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8(out.stdout).expect("UTF-8 help");
            assert!(stdout.starts_with(usage), "{script} {flag}: {stdout}");
        }
    }
}
