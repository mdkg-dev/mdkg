//! A host that starts agent turns can reuse the kernel's environment
//! names, harness IDs, session role (KERNELFIRST M5), process start time
//! (HOSTSTARTED), process parent (KPARENT), machine boot identity, and
//! event types. A host process such as the CLI or a server can set its
//! own store policy and record context in the kernel.
//!
//! Each item has one definition in its owning crate. A host can import
//! these names by linking only mdkg-api.

use std::ffi::OsString;

use crate::export_receipt::{BYTES_KEY, ENTRIES_KEY, Limits};
use crate::hook::live::Budget;

/// Machine test admission, non-acquiring inspection ([`LockSpec::identities`]), and trusted settings.
pub use mdkg_lock::{
    LockError, LockSpec, MachineProfile, ProfileValue, TestLock, machine_profile_path,
    machine_test_lock, read_machine_profile, take_machine_test_lock,
};

/// Read the stop audit's checkout budget from the machine profile selected
/// by `env` ([`crate::leases::BUDGET_KEYS`]): a host's
/// per-machine setting. A missing default profile, or an absent key, keeps
/// the kernel's default. Errors name the path.
pub fn checkout_budget(env: impl Fn(&str) -> Option<OsString>) -> Result<Budget, String> {
    let profile = read_machine_profile(env)?;
    crate::leases::budget_from_profile(
        crate::leases::BUDGET_KEYS.map(|key| {
            profile
                .get(key)
                .filter(|value| !matches!(value, ProfileValue::Null))
        }),
        |value| match value {
            ProfileValue::Number(number) => number.parse().ok(),
            _ => None,
        },
    )
    .map_err(|why| profile.error(why))
}

/// Read the export receipt limits from the machine profile selected by `env`.
/// A missing default profile uses the default limits. Errors for missing
/// explicit profiles, unreadable files and invalid profiles name the path.
pub fn export_receipt_limits(env: impl Fn(&str) -> Option<OsString>) -> Result<Limits, String> {
    export_receipt_limits_of(&read_machine_profile(env)?)
}

/// [`export_receipt_limits`] from a profile snapshot the caller already
/// read, so one run reads its machine profile once.
pub fn export_receipt_limits_of(profile: &MachineProfile) -> Result<Limits, String> {
    Limits::from_profile_values(
        [ENTRIES_KEY, BYTES_KEY].map(|key| {
            profile
                .get(key)
                .filter(|value| !matches!(value, ProfileValue::Null))
        }),
        |value| match value {
            ProfileValue::Number(number) => number.parse().ok(),
            _ => None,
        },
    )
    .map_err(|why| profile.error(why))
}

/// Read the credential gate's byte limits ([`crate::credentials::tree::FILE_BYTES_KEY`]
/// and [`crate::credentials::tree::TOTAL_BYTES_KEY`]) from the machine
/// profile selected by `env`, over the tree read's other defaults. A
/// missing default profile, or an absent or null key, keeps the default;
/// anything but a whole number above 0 is refused, naming the key. Errors
/// name the path.
pub fn credential_limits(
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<crate::credentials::tree::Limits, String> {
    use crate::credentials::tree::{FILE_BYTES_KEY, Limits as TreeLimits, TOTAL_BYTES_KEY};
    let profile = read_machine_profile(env)?;
    TreeLimits::from_profile_values(
        [FILE_BYTES_KEY, TOTAL_BYTES_KEY].map(|key| {
            profile
                .get(key)
                .filter(|value| !matches!(value, ProfileValue::Null))
        }),
        |value| match value {
            ProfileValue::Number(number) => number.parse().ok(),
            _ => None,
        },
    )
    .map_err(|why| profile.error(why))
}

/// The process's turn mark, and the actor and session it acts as when
/// the call names none.
pub use mdkg_ops::caller::{ACTOR_ENV, SESSION_ENV, TURN_MARK};

/// The branch the process treats as main, and the git common dir and
/// worktree a launcher pins it to.
pub use mdkg_git::{MAIN_REF_ENV, TRUSTED_COMMON_DIR_ENV, TRUSTED_WORKTREE_ENV};

/// A caller's checkout trust pins for [`crate::CallInputs`] and
/// [`crate::leases::inputs::Inputs`].
pub use mdkg_git::WorktreeTrust;

/// The host's switch that holds the coordinator store's upgrades for the
/// host's own activation.
pub use mdkg_coord_sqlite::REFUSE_UPGRADE_ENV;
pub use mdkg_coord_sqlite::snapshot::allow_single_op_cli_capture;

/// The trace a launcher's own record and mdkg calls carry (its
/// `--traceparent`, else a valid `$TRACEPARENT`).
pub use mdkg_coord_sqlite::log::record_traceparent;

/// Whether a value is a W3C `traceparent` the kernel takes
/// (`00-<32 hex trace id>-<16 hex parent id>-<2 hex flags>`, lowercase).
pub use mdkg_log::valid_traceparent;

/// Sets this process's coordinator store policy, before it opens any
/// store: `allow_upgrade` lets it upgrade any store, a managed one
/// included (`--allow-store-upgrade`), unless its host's switch
/// ([`REFUSE_UPGRADE_ENV`]) holds it; `read_only` forbids every store
/// write for the rest of the process (`--read-only`), with no way back.
/// [`crate::Upgrade::for_this_process`] reads the policy this sets.
pub fn set_store_policy(allow_upgrade: bool, read_only: bool) {
    if allow_upgrade {
        mdkg_coord_sqlite::allow_store_upgrades();
    }
    if read_only {
        mdkg_coord_sqlite::forbid_store_writes();
    }
}

/// Sets who this process's records name when a write names nobody, and
/// the trace they carry, once the host knows them. Only the first value
/// of each counts, and a `traceparent` that isn't valid
/// ([`valid_traceparent`]) changes nothing. A running call's own record
/// context ([`record_traceparent`]) wins over the process's.
pub fn set_record_context(actor: Option<&str>, traceparent: Option<&str>) {
    if let Some(actor) = actor {
        mdkg_coord_sqlite::log::set_record_actor(actor);
    }
    if let Some(traceparent) = traceparent {
        mdkg_coord_sqlite::log::set_record_traceparent(traceparent);
    }
}

/// The built-in harness ids and a session's role.
pub use mdkg_session::{Harness, Role};

/// A process's opaque start token, read in place at native precision.
/// Read it when the peer's request arrives and pass it to
/// [`crate::caller::of_pid`]. `None` when no process has the pid;
/// an error when its start can't be read.
pub use mdkg_session::host::start_token as started;

/// A process's parent pid, read in place by the kernel's own process
/// read ([`mdkg_session::seam::procs::parent`]: libproc on macOS,
/// `/proc/<pid>/stat` on Linux), with no process started. A pid whose
/// parent can't be read is refused, never answered with a guessed pid:
/// [`ParentRefused::Gone`] when no process has it, else
/// [`ParentRefused::Unreadable`].
pub fn parent(pid: u32) -> Result<u32, ParentRefused> {
    mdkg_session::seam::procs::parent(pid).ok_or_else(|| {
        if mdkg_session::host::pid_absent(pid) {
            ParentRefused::Gone { pid }
        } else {
            ParentRefused::Unreadable { pid }
        }
    })
}

/// Why [`parent`] has no answer for a pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentRefused {
    /// No process has the pid.
    Gone { pid: u32 },
    /// The process may run, but its parent can't be read here.
    Unreadable { pid: u32 },
}

impl std::fmt::Display for ParentRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone { pid } => write!(f, "no process has pid {pid}"),
            Self::Unreadable { pid } => write!(f, "process {pid}'s parent can't be read"),
        }
    }
}

impl std::error::Error for ParentRefused {}

/// The current machine boot's identity, as recorded in session rows.
/// The kernel reads it in process and returns `None` if it cannot be read.
pub use mdkg_session::host::this_boot;

/// Wire names for the events a host can select or match. Event types
/// are an open set: consumers should handle unknown names as well.
pub mod event_type {
    pub use crate::events::head::HEAD_CHANGED;
    pub use mdkg_format::event_type::*;
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;

    use super::{credential_limits, export_receipt_limits};
    use crate::export_receipt::Limits;

    struct ProfileFixture(PathBuf);

    impl ProfileFixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("mdkg-host-profile-{}", mdkg_format::Uuid7::now()));
            fs::create_dir(&path).expect("profile fixture directory");
            Self(path)
        }

        fn explicit(&self) -> PathBuf {
            self.0.join("machine.json")
        }

        fn env(&self, name: &str) -> Option<OsString> {
            match name {
                "MDKG_MACHINE_PROFILE" => Some(self.explicit().into_os_string()),
                "XDG_CONFIG_HOME" => Some(self.0.clone().into_os_string()),
                _ => None,
            }
        }

        fn refusal(&self) -> String {
            let error = export_receipt_limits(|name| self.env(name)).expect_err("invalid profile");
            assert!(
                error.contains(&self.explicit().display().to_string()),
                "{error}"
            );
            error
        }
    }

    impl Drop for ProfileFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_default_profile_uses_default_export_limits() {
        let fixture = ProfileFixture::new();
        let limits = export_receipt_limits(|name| match name {
            "MDKG_MACHINE_PROFILE" => Some(OsString::new()),
            _ => fixture.env(name),
        });
        assert_eq!(limits, Ok(Limits::default()));
    }

    #[test]
    fn missing_explicit_profile_is_refused_even_with_a_default_file() {
        let fixture = ProfileFixture::new();
        fs::create_dir(fixture.0.join("mdkg")).expect("default profile directory");
        fs::write(fixture.0.join("mdkg/machine.json"), "{}").expect("default profile");
        fixture.refusal();
    }

    #[test]
    fn malformed_profile_is_refused_even_in_an_unrelated_setting() {
        let fixture = ProfileFixture::new();
        for (json, reason) in [
            (
                r#"{"ci_env_max_entries":1,"other":tru}"#,
                "expected a JSON value",
            ),
            ("[]", "not a JSON object"),
            (
                r#"{"ci_env_max_entries":1,"ci_env_max_entr\u0069es":2}"#,
                "duplicate profile key",
            ),
        ] {
            fs::write(fixture.explicit(), json).expect("malformed profile fixture");
            let error = fixture.refusal();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn invalid_export_limit_names_the_profile_and_key() {
        let fixture = ProfileFixture::new();
        for value in ["0", "-1", "1.0", "1e0", "18446744073709551616", r#""2G""#] {
            fs::write(
                fixture.explicit(),
                format!(r#"{{"ci_env_max_bytes":{value}}}"#),
            )
            .expect("invalid limit fixture");
            let error = fixture.refusal();
            assert!(
                error.contains("ci_env_max_bytes: must be a whole number above 0"),
                "{error}"
            );
        }
    }

    #[test]
    fn oversized_profile_names_the_path() {
        let fixture = ProfileFixture::new();
        let mut json = b"{}".to_vec();
        json.resize(16 * 1024, b' ');
        fs::write(fixture.explicit(), &json).expect("profile at the byte ceiling");
        assert_eq!(
            export_receipt_limits(|name| fixture.env(name)),
            Ok(Limits::default())
        );

        json.push(b' ');
        fs::write(fixture.explicit(), json).expect("profile one byte over the ceiling");
        let error = fixture.refusal();
        assert!(error.contains("exceeds 16384 bytes"), "{error}");
    }

    #[test]
    fn configured_profile_supplies_export_limits() {
        let fixture = ProfileFixture::new();
        fs::write(
            fixture.explicit(),
            r#"{"ci_env_max_entries":400000,"ci_env_max_bytes":18446744073709551615,"other":[{}]}"#,
        )
        .expect("explicit profile");
        assert_eq!(
            export_receipt_limits(|name| fixture.env(name)),
            Ok(Limits {
                max_entries: 400_000,
                max_bytes: u64::MAX,
            })
        );

        fs::create_dir(fixture.0.join("mdkg")).expect("default profile directory");
        fs::write(
            fixture.0.join("mdkg/machine.json"),
            r#"{"ci_env_max_entries":null,"ci_env_max_bytes":8589934592}"#,
        )
        .expect("default profile");
        assert_eq!(
            export_receipt_limits(|name| match name {
                "MDKG_MACHINE_PROFILE" => None,
                _ => fixture.env(name),
            }),
            Ok(Limits {
                max_bytes: 8 * 1024 * 1024 * 1024,
                ..Limits::default()
            })
        );
    }

    /// CREDTREE (xcheck.md §4.1): the credential gate's two byte limits come
    /// from the profile; absent and null keep the defaults, a valid value
    /// overrides, and anything but a whole number above 0 refuses, naming
    /// the key and the profile.
    #[test]
    fn the_credential_limits_come_from_the_profile() {
        use crate::credentials::tree::Limits as TreeLimits;
        let fixture = ProfileFixture::new();
        let read = || credential_limits(|name| fixture.env(name));
        fs::write(fixture.explicit(), r#"{"other":1}"#).expect("profile");
        assert_eq!(read(), Ok(TreeLimits::DEFAULT));
        fs::write(
            fixture.explicit(),
            r#"{"credential_max_file_bytes":null,"credential_max_bytes":null}"#,
        )
        .expect("profile");
        assert_eq!(read(), Ok(TreeLimits::DEFAULT));
        fs::write(
            fixture.explicit(),
            r#"{"credential_max_file_bytes":4096,"credential_max_bytes":18446744073709551615}"#,
        )
        .expect("profile");
        assert_eq!(
            read(),
            Ok(TreeLimits {
                file_bytes: 4096,
                total_bytes: u64::MAX,
                ..TreeLimits::DEFAULT
            })
        );
        for key in ["credential_max_file_bytes", "credential_max_bytes"] {
            for value in ["0", "-1", "1.5", r#""16M""#, "18446744073709551616"] {
                fs::write(fixture.explicit(), format!(r#"{{"{key}":{value}}}"#)).expect("profile");
                let error = read().expect_err("an invalid limit");
                assert!(
                    error.contains(&format!("{key}: must be a whole number above 0")),
                    "{error}"
                );
                assert!(
                    error.contains(&fixture.explicit().display().to_string()),
                    "{error}"
                );
            }
        }
    }
}
