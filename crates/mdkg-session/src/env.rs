//! Where a harness child's environment variables come from: this
//! process's own, or the set an in-process host gives through its call.
//! The kernel's call inputs carry it ([`Source`]), and the launcher's
//! environment filter (mdkg-run's `env::Environment`) reads it; it moved
//! here from mdkg-run so the kernel names it without the launcher (C16).

use std::ffi::{OsStr, OsString};

/// Where a child's variables come from before the launcher's environment
/// filter takes them: this process's own environment, or the set an in-process host
/// gives through its call. A child built from a given set never reads
/// this process's environment, whatever the mode: the allowlist takes
/// from the set what it passes, `env.inherit` takes the whole set, and
/// both withhold keys and pins as for this process's. Its `Debug` shows
/// names only, never a value.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum Source {
    /// This process's environment (the CLI and the supervisors).
    #[default]
    Process,
    /// The variables the host gave, the only ones a child may take.
    Given(Vec<(OsString, OsString)>),
}

impl Source {
    /// The variable `name`: from this process's environment, or the set's.
    pub fn var(&self, name: &str) -> Option<OsString> {
        match self {
            Self::Process => std::env::var_os(name),
            Self::Given(vars) => vars
                .iter()
                .find(|(k, _)| k.as_os_str() == OsStr::new(name))
                .map(|(_, v)| v.clone()),
        }
    }
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Process => f.write_str("Process"),
            Self::Given(vars) => f
                .debug_tuple("Given")
                .field(&vars.iter().map(|(k, _)| k).collect::<Vec<_>>())
                .finish(),
        }
    }
}
