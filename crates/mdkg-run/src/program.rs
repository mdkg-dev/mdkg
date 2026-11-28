//! The program the launcher names to its agents: this binary, as their
//! turns, allow rules, MCP configs and agent commands call it. The
//! launcher's own knowledge: the kernel holds no launcher program
//! (PROGRAMOPT).

use std::path::PathBuf;

use mdkg_session::program::runs_program;

/// This binary, as the launcher names it to its agents: the `mdkg`
/// program their turns run and their allow rules name, and the one MCP
/// configs and agent commands start. Its bare file name when that name on
/// `PATH` is this same file or cargo-dist's npm launcher for it, so
/// upgrades that move the binary keep working. Otherwise its path as
/// invoked, absolute but with links left as they are, so `mdkg` never
/// means whatever else `PATH` finds under that name (0.6.0's CLI on many
/// machines). The launcher's own knowledge: the kernel holds no launcher
/// program.
pub fn this_binary() -> PathBuf {
    let Ok(exe) = std::env::current_exe() else {
        return PathBuf::from("mdkg");
    };
    let exe = std::path::absolute(&exe).unwrap_or(exe);
    match exe.file_name() {
        Some(name) if on_path(name).is_some_and(|found| runs_program(&found, &exe)) => {
            PathBuf::from(name)
        }
        _ => exe,
    }
}

/// The file a shell would run for `name`: the first `PATH` entry holding
/// an executable file of that name. `None` when an empty or relative entry
/// comes first, since that one depends on the folder a command runs from,
/// which differs from agent to agent (review of 16e4ca3).
fn on_path(name: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::var_os("PATH")?;
    for d in std::env::split_paths(&path) {
        if d.as_os_str().is_empty() || !d.is_absolute() {
            return None;
        }
        let p = d.join(name);
        if std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            return Some(p);
        }
    }
    None
}
