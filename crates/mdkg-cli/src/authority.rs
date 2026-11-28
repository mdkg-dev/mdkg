//! The CLI edge of the shared configured lease-authority mechanism.

pub(crate) fn inputs() -> mdkg_api::config::CallerEnv {
    let mut env = crate::config_cmd::caller_env();
    // Preserve the CLI's account-home fallback when HOME is unset.
    env.account_home = std::env::home_dir();
    env
}
