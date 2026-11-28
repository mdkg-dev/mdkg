//! The machine's limits: build jobs, test threads, niceness, the machine
//! test lock and the 0.6.0 oracle. Each comes from a flag, else the
//! environment, else the machine profile, else the default applies.
//!
//! The profile is the machine's settings file (`$MDKG_MACHINE_PROFILE`,
//! else `mdkg/machine.json` under `$XDG_CONFIG_HOME` or `$HOME/.config`).
//! Unknown keys are ignored, and a bad value fails naming its key
//! without repeating the value.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mdkg_api::host::{LockSpec, MachineProfile, ProfileValue, read_machine_profile};

/// Where a limit's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Flag(&'static str),
    Env(&'static str),
    Profile(&'static str),
    Default,
    Unset,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Flag(name) => write!(f, "flag {name}"),
            Source::Env(name) => write!(f, "environment {name}"),
            Source::Profile(key) => write!(f, "profile {key}"),
            Source::Default => f.write_str("default"),
            Source::Unset => f.write_str("unset"),
        }
    }
}

/// One limit: its value, if any, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit<T> {
    pub value: Option<T>,
    pub source: Source,
}

impl<T> Limit<T> {
    fn unset() -> Self {
        Limit {
            value: None,
            source: Source::Unset,
        }
    }
}

/// The flags that outrank the environment and the profile.
#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub jobs: Option<String>,
    pub test_threads: Option<String>,
}

/// Every limit, read once.
#[derive(Debug)]
pub struct Machine {
    /// The profile's path, and whether it was there.
    pub profile: Option<(PathBuf, bool)>,
    /// Cargo's build jobs (`CARGO_BUILD_JOBS` on every cargo child).
    pub jobs: Limit<String>,
    /// nextest's test threads (`--test-threads`).
    pub test_threads: Limit<String>,
    /// This process's niceness, which its children inherit.
    pub nice: Limit<i32>,
    /// Resolved machine lock settings.
    pub lock: LockSpec,
    /// The machine test lock's file.
    pub test_lock: Limit<PathBuf>,
    /// How long to wait for the test lock.
    pub test_lock_wait: Limit<Duration>,
    /// The 0.6.0 oracle: Node 24 and mdkg 0.6.0's `dist/cli.js`.
    pub oracle_node: Limit<PathBuf>,
    pub oracle_cli: Limit<PathBuf>,
    /// The profile snapshot every limit above came from (empty when it is
    /// absent), for the settings other readers resolve themselves:
    /// `--ci-env`'s budgets and the runner's `first_launch_dir`.
    pub settings: MachineProfile,
}

/// A value nextest's `--test-threads` and cargo's jobs take: a whole number
/// other than 0 (negative: that many fewer than the CPUs).
fn count(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty()
        && digits.len() <= 4
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0')
}

fn threads(value: &str) -> bool {
    value == "num-cpus" || count(value)
}

fn jobs(value: &str) -> bool {
    value == "default" || count(value)
}

const THREADS_RULE: &str =
    "must be a whole number other than 0 (negative: that many fewer than the CPUs) or num-cpus";
const JOBS_RULE: &str =
    "must be a whole number other than 0 (negative: that many fewer than the CPUs) or default";

impl Machine {
    /// Reads every limit from `flags`, the environment `env` gives and the
    /// profile.
    pub fn load(flags: &Flags, env: &dyn Fn(&str) -> Option<OsString>) -> Result<Machine, String> {
        let env_value = |name: &str| env(name).filter(|v| !v.is_empty());
        let env_text = |name: &str| env_value(name).and_then(|v| v.into_string().ok());
        let profile = read_machine_profile(env_value)?;
        let lock = profile.test_lock(env_value)?;
        let home = env_value("HOME");
        let reader = Reader {
            profile: &profile,
            home: home.as_deref().map(Path::new),
        };

        let jobs = reader.choose(
            flags.jobs.as_deref().map(|v| ("--jobs", v.to_owned())),
            "CARGO_BUILD_JOBS",
            env_text("CARGO_BUILD_JOBS"),
            "build_jobs",
            jobs,
            JOBS_RULE,
        )?;
        let test_threads = reader.choose(
            flags
                .test_threads
                .as_deref()
                .map(|v| ("--test-threads", v.to_owned())),
            "NEXTEST_TEST_THREADS",
            env_text("NEXTEST_TEST_THREADS"),
            "test_threads",
            threads,
            THREADS_RULE,
        )?;
        let nice = match reader.integer("build_nice")? {
            Some(n) if (-20..=19).contains(&n) => Limit {
                value: Some(i32::try_from(n).unwrap_or(0)),
                source: Source::Profile("build_nice"),
            },
            Some(_) => {
                return Err("profile build_nice: must be a whole number from -20 to 19".into());
            }
            None => Limit::unset(),
        };
        let test_lock = Limit {
            value: Some(lock.path.clone()),
            source: if lock.configured_path {
                Source::Profile("test_lock")
            } else {
                Source::Default
            },
        };
        let test_lock_wait = Limit {
            value: Some(lock.wait),
            source: if lock.configured_wait {
                Source::Profile("test_lock_wait_s")
            } else {
                Source::Default
            },
        };
        let oracle = |var: &'static str, key: &'static str| -> Result<Limit<PathBuf>, String> {
            if let Some(value) = env_value(var) {
                if !Path::new(&value).is_absolute() {
                    return Err(format!("environment {var}: must be an absolute path"));
                }
                return Ok(Limit {
                    value: Some(PathBuf::from(value)),
                    source: Source::Env(var),
                });
            }
            Ok(match reader.path(key)? {
                Some(path) => Limit {
                    value: Some(path),
                    source: Source::Profile(key),
                },
                None => Limit::unset(),
            })
        };
        Ok(Machine {
            profile: profile
                .source()
                .map(|(path, found)| (path.to_path_buf(), found)),
            jobs,
            test_threads,
            nice,
            lock,
            test_lock,
            test_lock_wait,
            oracle_node: oracle("MDKG_NODE24", "oracle_node")?,
            oracle_cli: oracle("MDKG_TS_CLI", "oracle_cli")?,
            settings: profile,
        })
    }

    /// The 0.6.0 oracle's two paths, when both name files.
    pub fn oracle(&self) -> Option<(&Path, &Path)> {
        let node = self.oracle_node.value.as_deref()?;
        let cli = self.oracle_cli.value.as_deref()?;
        (node.is_file() && cli.is_file()).then_some((node, cli))
    }

    /// `xtask machine`'s lines: each limit, its value and its source.
    pub fn describe(&self) -> Vec<String> {
        fn line<T>(
            name: &str,
            limit: &Limit<T>,
            show: impl Fn(&T) -> String,
            unset: &str,
        ) -> String {
            match &limit.value {
                Some(value) => format!("{name}: {} ({})", show(value), limit.source),
                None => format!("{name}: unset ({unset})"),
            }
        }
        let profile = match &self.profile {
            Some((path, true)) => format!("profile: {}", path.display()),
            Some((path, false)) => format!("profile: {} (absent)", path.display()),
            None => "profile: none (no MDKG_MACHINE_PROFILE or config directory)".to_owned(),
        };
        let mut lock_wait = line(
            "lock wait",
            &self.test_lock_wait,
            |d| format!("{} s", d.as_secs()),
            "profile test_lock_wait_s",
        );
        if self.test_lock_wait.source == Source::Default {
            lock_wait.push_str(". Configure test_lock_wait_s in the machine profile.");
        }
        // Above one slot only, so a one-slot report stays as it was.
        let slots = (self.lock.slots > 1).then(|| {
            let source = if self.lock.configured_slots {
                Source::Profile("test_lock_slots")
            } else {
                Source::Default
            };
            format!("test lock slots: {} ({source})", self.lock.slots)
        });
        let mut lines = vec![
            profile,
            line("build jobs", &self.jobs, String::clone, "cargo's default"),
            line(
                "test threads",
                &self.test_threads,
                String::clone,
                ".config/nextest.toml",
            ),
            line("niceness", &self.nice, i32::to_string, "unchanged"),
            line(
                "test lock",
                &self.test_lock,
                |p| p.display().to_string(),
                "none",
            ),
            format!("test lock required: {}", self.lock.required),
            lock_wait,
            line(
                "oracle node",
                &self.oracle_node,
                |p| p.display().to_string(),
                "0.6 checks skip",
            ),
            line(
                "oracle cli",
                &self.oracle_cli,
                |p| p.display().to_string(),
                "0.6 checks skip",
            ),
        ];
        if let Some(slots) = slots {
            lines.insert(5, slots);
        }
        lines
    }
}

struct Reader<'a> {
    profile: &'a MachineProfile,
    home: Option<&'a Path>,
}

impl Reader<'_> {
    /// A flag, else the variable, else the profile key; each checked by
    /// `valid`.
    fn choose(
        &self,
        flag: Option<(&'static str, String)>,
        var: &'static str,
        env: Option<String>,
        key: &'static str,
        valid: fn(&str) -> bool,
        rule: &str,
    ) -> Result<Limit<String>, String> {
        if let Some((name, value)) = flag {
            if !valid(&value) {
                return Err(format!("flag {name}: {rule}"));
            }
            return Ok(Limit {
                value: Some(value),
                source: Source::Flag(name),
            });
        }
        if let Some(value) = env {
            if !valid(&value) {
                return Err(format!("environment {var}: {rule}"));
            }
            return Ok(Limit {
                value: Some(value),
                source: Source::Env(var),
            });
        }
        let value = match self.profile.get(key) {
            None | Some(ProfileValue::Null) => return Ok(Limit::unset()),
            Some(ProfileValue::Number(value) | ProfileValue::String(value)) => value,
            Some(_) => return Err(format!("profile {key}: {rule}")),
        };
        if !valid(value) {
            return Err(format!("profile {key}: {rule}"));
        }
        Ok(Limit {
            value: Some(value.clone()),
            source: Source::Profile(key),
        })
    }

    fn integer(&self, key: &str) -> Result<Option<i64>, String> {
        match self.profile.get(key) {
            None | Some(ProfileValue::Null) => Ok(None),
            Some(ProfileValue::Number(n)) if n != "-0" => n
                .parse()
                .map(Some)
                .map_err(|_| format!("profile {key}: must be a whole number")),
            Some(_) => Err(format!("profile {key}: must be a whole number")),
        }
    }

    /// An absolute path, or one under `~/` (the account's HOME).
    fn path(&self, key: &str) -> Result<Option<PathBuf>, String> {
        let text = match self.profile.get(key) {
            None | Some(ProfileValue::Null) => return Ok(None),
            Some(ProfileValue::String(s)) if !s.is_empty() => s,
            Some(_) => return Err(format!("profile {key}: must be a path")),
        };
        if let Some(rest) = text.strip_prefix("~/") {
            let home = self
                .home
                .ok_or_else(|| format!("profile {key}: names ~/ with no HOME"))?;
            return Ok(Some(home.join(rest)));
        }
        if !Path::new(text).is_absolute() {
            return Err(format!("profile {key}: must be an absolute path"));
        }
        Ok(Some(PathBuf::from(text)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;

    fn fixture_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtask-machine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        dir.join(format!("{n}.json"))
    }

    fn load(
        flags: &Flags,
        vars: &[(&str, &str)],
        profile: Option<&str>,
    ) -> Result<Machine, String> {
        let path = fixture_path();
        match profile {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
        let mut env: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(*v)))
            .collect();
        if profile.is_some() {
            env.insert("MDKG_MACHINE_PROFILE".into(), path.clone().into_os_string());
        }
        env.insert("HOME".into(), "/Users/u".into());
        let machine = Machine::load(flags, &|name| env.get(name).cloned());
        let _ = std::fs::remove_file(&path);
        machine
    }

    #[test]
    fn a_replaced_profile_cannot_mix_lock_and_build_settings() {
        let path = fixture_path();
        let replacement = path.with_extension("replacement");
        std::fs::write(&path, r#"{"build_jobs":3,"test_lock_wait_s":5}"#).unwrap();
        std::fs::write(&replacement, r#"{"build_jobs":8,"test_lock_wait_s":10}"#).unwrap();

        let replaced = Cell::new(false);
        let result = Machine::load(&Flags::default(), &|name| match name {
            "MDKG_MACHINE_PROFILE" => Some(path.clone().into_os_string()),
            "HOME" => {
                // HOME is requested while resolving lock settings, after the
                // explicit profile has been read.
                if !replaced.replace(true) {
                    std::fs::rename(&replacement, &path).unwrap();
                }
                Some("/Users/u".into())
            }
            _ => None,
        });
        std::fs::remove_file(path).unwrap();
        assert!(replaced.get());
        let machine = result.unwrap();
        assert_eq!(machine.lock.wait, Duration::from_secs(5));
        assert_eq!(machine.jobs.value.as_deref(), Some("3"));
    }

    #[test]
    fn an_unrelated_json_number_does_not_need_to_fit_a_float() {
        let machine = load(
            &Flags::default(),
            &[],
            Some(r#"{"test_lock_wait_s":5,"build_jobs":3,"other":1e400}"#),
        )
        .unwrap();
        assert_eq!(machine.lock.wait, Duration::from_secs(5));
        assert_eq!(machine.jobs.value.as_deref(), Some("3"));
    }

    #[test]
    fn a_flag_outranks_the_environment_which_outranks_the_profile() {
        let profile =
            r#"{"build_jobs": 4, "test_threads": "6", "checks": {"x": 1}, "slots_rustc": 10}"#;
        let m = load(&Flags::default(), &[], Some(profile)).unwrap();
        assert_eq!(m.jobs.value.as_deref(), Some("4"));
        assert_eq!(m.jobs.source, Source::Profile("build_jobs"));
        assert_eq!(m.test_threads.value.as_deref(), Some("6"));

        let env = [
            ("CARGO_BUILD_JOBS", "3"),
            ("NEXTEST_TEST_THREADS", "num-cpus"),
        ];
        let m = load(&Flags::default(), &env, Some(profile)).unwrap();
        assert_eq!(m.jobs.value.as_deref(), Some("3"));
        assert_eq!(m.jobs.source, Source::Env("CARGO_BUILD_JOBS"));
        assert_eq!(m.test_threads.value.as_deref(), Some("num-cpus"));

        let flags = Flags {
            jobs: Some("2".into()),
            test_threads: Some("-2".into()),
        };
        let m = load(&flags, &env, Some(profile)).unwrap();
        assert_eq!(m.jobs.source, Source::Flag("--jobs"));
        assert_eq!(m.test_threads.value.as_deref(), Some("-2"));

        // Empty variables are unset; jobs and threads then use tool defaults.
        let m = load(&Flags::default(), &[("CARGO_BUILD_JOBS", "")], None).unwrap();
        assert_eq!(m.jobs, Limit::unset());
        assert_eq!(m.test_threads, Limit::unset());
        assert!(m.describe()[0].ends_with("(absent)"));
    }

    #[test]
    fn the_profile_and_lock_default_to_xdg_with_home_fallbacks() {
        let home = std::env::temp_dir().join(format!("xtask-machine-xdg-{}", std::process::id()));
        let config = home.join("config");
        let state = home.join("state");
        let profile = config.join("mdkg/machine.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, r#"{"build_jobs": 4}"#).unwrap();
        let m = Machine::load(&Flags::default(), &|name| match name {
            "HOME" => Some(home.as_os_str().to_owned()),
            "XDG_CONFIG_HOME" => Some(config.as_os_str().to_owned()),
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(m.profile, Some((profile, true)));
        assert_eq!(m.jobs.source, Source::Profile("build_jobs"));
        let lock_path = state.join("mdkg/machine-tests.lock");
        assert_eq!(m.test_lock.value.as_deref(), Some(lock_path.as_path()));
        assert_eq!(m.test_lock.source, Source::Default);
        let lines = m.describe();
        assert!(
            lines.iter().any(|line| line
                == "lock wait: 600 s (default). Configure test_lock_wait_s in the machine profile."),
            "{lines:?}"
        );
        assert!(!lock_path.parent().unwrap().exists());

        let m = Machine::load(&Flags::default(), &|name| match name {
            "HOME" => Some(home.as_os_str().to_owned()),
            "XDG_CONFIG_HOME" => Some("relative/config".into()),
            "XDG_STATE_HOME" => Some(OsString::new()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            m.profile,
            Some((home.join(".config/mdkg/machine.json"), false))
        );
        assert_eq!(
            m.test_lock.value,
            Some(home.join(".local/state/mdkg/machine-tests.lock"))
        );
        assert!(Machine::load(&Flags::default(), &|_| None).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_bad_value_fails_naming_its_key_and_not_the_value() {
        for (vars, profile, key) in [
            (
                vec![("NEXTEST_TEST_THREADS", "0")],
                None,
                "NEXTEST_TEST_THREADS",
            ),
            (
                vec![("NEXTEST_TEST_THREADS", "8 --no-capture")],
                None,
                "NEXTEST_TEST_THREADS",
            ),
            (
                vec![("NEXTEST_TEST_THREADS", "08")],
                None,
                "NEXTEST_TEST_THREADS",
            ),
            (
                vec![("NEXTEST_TEST_THREADS", "\u{668}")],
                None,
                "NEXTEST_TEST_THREADS",
            ),
            (
                vec![("CARGO_BUILD_JOBS", "not-a-count")],
                None,
                "CARGO_BUILD_JOBS",
            ),
            (vec![], Some(r#"{"test_threads": 0}"#), "test_threads"),
            (vec![], Some(r#"{"build_jobs": [4]}"#), "build_jobs"),
            (vec![], Some(r#"{"build_nice": 40}"#), "build_nice"),
            (vec![], Some(r#"{"build_nice": -0}"#), "build_nice"),
            (
                vec![],
                Some(r#"{"test_lock": "relative/lock"}"#),
                "test_lock",
            ),
            (
                vec![],
                Some(r#"{"test_lock_wait_s": 0}"#),
                "test_lock_wait_s",
            ),
            (vec![("MDKG_NODE24", "node")], None, "MDKG_NODE24"),
            (vec![], Some("[1]"), "not a JSON object"),
        ] {
            let err = load(&Flags::default(), &vars, profile).unwrap_err();
            assert!(err.contains(key), "{err}");
            // ("0" is in the rule's own words.)
            for (_, value) in vars.iter().filter(|(_, v)| v.len() > 2) {
                assert!(!err.contains(value), "{err} repeats {value}");
            }
        }
    }

    #[test]
    fn the_lock_and_oracle_come_from_the_profile() {
        let profile = r#"{"test_lock": "~/.local/state/x.lock", "test_lock_wait_s": 600,
            "build_nice": 10, "oracle_node": "/opt/node", "oracle_cli": "/opt/cli.js"}"#;
        let m = load(
            &Flags::default(),
            &[
                ("MDKG_TS_CLI", "/env/cli.js"),
                ("XDG_CONFIG_HOME", "/xdg/config"),
                ("XDG_STATE_HOME", "/xdg/state"),
            ],
            Some(profile),
        )
        .unwrap();
        assert_eq!(
            m.test_lock.value.as_deref(),
            Some(Path::new("/Users/u/.local/state/x.lock"))
        );
        assert_eq!(m.test_lock.source, Source::Profile("test_lock"));
        assert_eq!(m.test_lock_wait.value, Some(Duration::from_secs(600)));
        assert_eq!(m.nice.value, Some(10));
        assert_eq!(m.oracle_node.source, Source::Profile("oracle_node"));
        assert_eq!(m.oracle_cli.source, Source::Env("MDKG_TS_CLI"));
        // Neither file exists, so the 0.6 checks skip.
        assert!(m.oracle().is_none());
        let lines = m.describe();
        assert!(
            lines
                .iter()
                .any(|l| l == "lock wait: 600 s (profile test_lock_wait_s)"),
            "{lines:?}"
        );
    }
}
