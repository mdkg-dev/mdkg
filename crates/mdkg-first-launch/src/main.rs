//! `mdkg-first-launch <program> [args...]`: see the library's docs.

fn main() -> std::process::ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let status = mdkg_first_launch::run(&args, |name| std::env::var_os(name));
    std::process::ExitCode::from(u8::try_from(status).unwrap_or(1))
}
