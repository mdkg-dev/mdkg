//! The host receipt, `mdkg.release-gate.host.v1`: its shape, its strict
//! parse and its write.
//!
//! The parse refuses, as `mdkg_api::export_receipt` does, a file over
//! [`MAX_RECEIPT`] bytes, a byte-order mark, text that isn't UTF-8 or
//! isn't a JSON object; then a duplicate key in any object; then another
//! schema ([`GateError::Unsupported`]); then an unknown field or missing
//! required field.

use std::io::Write as _;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

use super::{GateError, ProbeTimeoutSecs};

/// The receipt's schema.
pub const SCHEMA: &str = "mdkg.release-gate.host.v1";

/// The largest receipt read.
pub const MAX_RECEIPT: usize = 1 << 20;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// A host receipt: the checkout `head` (E) the gate ran on, the rules
/// file's hash, each binary by role, and each case's verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: String,
    pub head: String,
    pub rules_sha256: String,
    /// The per-process probe bound. Earlier v1 receipts omit this field.
    #[serde(
        default,
        deserialize_with = "present_probe_timeout",
        skip_serializing_if = "Option::is_none"
    )]
    pub probe_timeout_secs: Option<ProbeTimeoutSecs>,
    pub binaries: Vec<Binary>,
    pub cases: Vec<Case>,
}

fn present_probe_timeout<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ProbeTimeoutSecs>, D::Error> {
    ProbeTimeoutSecs::deserialize(deserializer)
        .map(Some)
        .map_err(|error| {
            serde::de::Error::custom(format_args!("invalid probe_timeout_secs ({error})"))
        })
}

/// A binary the gate ran, by role: its canonical path, SHA-256, and the
/// version and commit its `--version` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binary {
    pub role: String,
    pub path: String,
    pub sha256: String,
    pub version: String,
    pub commit: String,
}

/// One case's verdict, and the binary role it ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub status: String,
    pub binary_role: String,
}

fn invalid(why: impl std::fmt::Display) -> GateError {
    GateError::Invalid(why.to_string())
}

/// Parses a receipt strictly (see the module's docs).
pub fn parse(bytes: &[u8]) -> Result<Receipt, GateError> {
    if bytes.len() > MAX_RECEIPT {
        return Err(invalid(format!("over the {MAX_RECEIPT}-byte limit")));
    }
    if bytes.starts_with(UTF8_BOM) {
        return Err(invalid("it starts with a byte-order mark"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| invalid(format!("not UTF-8: {e}")))?;
    if !text
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{')
    {
        return Err(invalid("not a JSON object"));
    }
    let value = crate::strict_json::parse(text).map_err(invalid)?;
    let schema = value["schema"]
        .as_str()
        .ok_or_else(|| invalid("missing or invalid schema"))?;
    if schema != SCHEMA {
        return Err(GateError::Unsupported(schema.into()));
    }
    for field in ["binaries", "cases"] {
        if !value[field]
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_object))
        {
            return Err(invalid(format!("{field} must be an array of objects")));
        }
    }
    serde_json::from_value(value).map_err(invalid)
}

/// Writes `receipt` to `out` whole or not at all: a new file beside it,
/// synced, then renamed over it.
pub fn write(out: &Path, receipt: &Receipt) -> Result<(), String> {
    let mut json = serde_json::to_string_pretty(receipt).map_err(|e| e.to_string())?;
    json.push('\n');
    let name = out
        .file_name()
        .ok_or_else(|| format!("{}: not a file name", out.display()))?;
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let written = file
        .write_all(json.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, out));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", out.display()));
    }
    Ok(())
}
