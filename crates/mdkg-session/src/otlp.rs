//! The config's `telemetry` section: where a supervisor's OpenTelemetry
//! spans go, and when that file rotates. The kernel's `config set` checks
//! it; the launcher's turn telemetry (`mdkg_run::turn::otlp`) writes it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::RunError;

/// The size past which the file rotates, by default.
pub const DEFAULT_ROTATE_BYTES: u64 = 64 << 20;
/// The age in days past which the file rotates, by default.
pub const DEFAULT_ROTATE_DAYS: u64 = 7;

/// Where a supervisor's spans go, and when that file rotates.
#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    /// The file; a relative one is under the run folder.
    pub path: PathBuf,
    pub rotate_bytes: u64,
    pub rotate_age: Duration,
}

impl Export {
    /// The file, a relative one under the run folder `dir`.
    pub fn file(&self, dir: &Path) -> PathBuf {
        if self.path.is_absolute() {
            self.path.clone()
        } else {
            dir.join(&self.path)
        }
    }
}

/// The config's `telemetry` section: none unless `otlp_file` is set.
pub fn from_config(config: &Value) -> Result<Option<Export>, RunError> {
    let Some(t) = config.get("telemetry").filter(|t| !t.is_null()) else {
        return Ok(None);
    };
    let bad = |what: &str| RunError::usage("usage.invalid_arguments", format!("telemetry: {what}"));
    let Some(t) = t.as_object() else {
        return Err(bad("must be an object"));
    };
    let path = match t.get("otlp_file") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => PathBuf::from(s),
        Some(_) => return Err(bad("otlp_file must be a file path")),
    };
    let number = |key: &str, default: u64| match t.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| bad(&format!("{key} must be a positive whole number"))),
    };
    Ok(Some(Export {
        path,
        rotate_bytes: number("otlp_rotate_bytes", DEFAULT_ROTATE_BYTES)?,
        rotate_age: Duration::from_secs(
            number("otlp_rotate_days", DEFAULT_ROTATE_DAYS)?.saturating_mul(86_400),
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_config_turns_the_export_on_only_with_a_file() {
        assert_eq!(from_config(&json!({})).unwrap(), None);
        assert_eq!(from_config(&json!({"telemetry": {}})).unwrap(), None);
        let on = from_config(&json!({"telemetry": {"otlp_file": "telemetry/turns.jsonl"}}))
            .unwrap()
            .unwrap();
        assert_eq!(on.path, PathBuf::from("telemetry/turns.jsonl"));
        assert_eq!(on.rotate_bytes, DEFAULT_ROTATE_BYTES);
        assert_eq!(on.rotate_age, Duration::from_secs(7 * 86_400));
        let set = from_config(&json!({"telemetry": {"otlp_file": "/t/x.jsonl",
            "otlp_rotate_bytes": 100, "otlp_rotate_days": 1}}))
        .unwrap()
        .unwrap();
        assert_eq!(set.rotate_bytes, 100);
        assert_eq!(set.rotate_age, Duration::from_secs(86_400));
        for bad in [
            json!({"telemetry": "x"}),
            json!({"telemetry": {"otlp_file": 3}}),
            json!({"telemetry": {"otlp_file": " "}}),
            json!({"telemetry": {"otlp_file": "x", "otlp_rotate_bytes": 0}}),
        ] {
            assert!(from_config(&bad).is_err(), "{bad}");
        }
    }
}
