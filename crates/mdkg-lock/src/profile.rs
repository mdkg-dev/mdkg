//! The strict std-only machine profile reader.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{LockSpec, MAX_TEST_LOCK_SLOTS};

/// The profile key naming the folder that holds the first-launch lock.
const KEY: &str = "first_launch_dir";
const MAX_PROFILE_BYTES: usize = 16 * 1024;

/// The profile path: `MDKG_MACHINE_PROFILE`, otherwise `mdkg/machine.json`
/// under an absolute `XDG_CONFIG_HOME` or `$HOME/.config`.
pub fn machine_profile_path(env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    resolve_machine_profile(env).map(|(path, _)| path)
}

fn resolve_machine_profile(env: impl Fn(&str) -> Option<PathBuf>) -> Option<(PathBuf, bool)> {
    if let Some(path) = env("MDKG_MACHINE_PROFILE").filter(|p| !p.as_os_str().is_empty()) {
        return Some((path, true));
    }
    env("XDG_CONFIG_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env("HOME")
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })
        .map(|base| (base.join("mdkg/machine.json"), false))
}

/// One parsed snapshot of the selected machine profile.
#[derive(Default)]
pub struct MachineProfile {
    source: Option<(PathBuf, bool)>,
    fields: BTreeMap<String, ProfileValue>,
}

impl fmt::Debug for MachineProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MachineProfile")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Values of top-level profile keys. Arrays and objects are validated as
/// JSON. Numbers retain their original spelling for each setting to interpret.
#[derive(Debug)]
pub enum ProfileValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    ObjectOrArray,
}

impl MachineProfile {
    /// The selected path and whether the file was present.
    pub fn source(&self) -> Option<(&Path, bool)> {
        self.source
            .as_ref()
            .map(|(path, found)| (path.as_path(), *found))
    }

    pub fn get(&self, key: &str) -> Option<&ProfileValue> {
        self.fields.get(key)
    }

    /// Include the path in an error about a setting read from the profile.
    pub fn error(&self, why: String) -> String {
        match self.source() {
            Some((path, true)) => profile_error(path, why),
            _ => why,
        }
    }

    /// Resolve the lock from this same profile and the trusted environment.
    pub fn test_lock(&self, env: impl Fn(&str) -> Option<OsString>) -> Result<LockSpec, String> {
        test_lock_settings(env, self).map_err(|why| self.error(why))
    }
}

fn profile_error(path: &Path, why: impl fmt::Display) -> String {
    format!("machine profile {}: {why}", path.display())
}

/// Read a regular machine profile up to 16 KiB. A missing default profile
/// supplies no settings. File and JSON errors, including repeated top-level
/// keys, name the selected path.
pub fn read_machine_profile(
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<MachineProfile, String> {
    let Some((path, explicit)) = resolve_machine_profile(|name| env(name).map(PathBuf::from))
    else {
        return Ok(MachineProfile::default());
    };
    let file = match open_profile(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !explicit => {
            return Ok(MachineProfile {
                source: Some((path, false)),
                ..MachineProfile::default()
            });
        }
        Err(e) => return Err(profile_error(&path, e)),
    };
    let mut text = Vec::new();
    file.take((MAX_PROFILE_BYTES + 1) as u64)
        .read_to_end(&mut text)
        .map_err(|e| profile_error(&path, e))?;
    if text.len() > MAX_PROFILE_BYTES {
        return Err(profile_error(
            &path,
            format_args!("exceeds {MAX_PROFILE_BYTES} bytes"),
        ));
    }
    let fields = parse_profile(&text).map_err(|why| profile_error(&path, why))?;
    Ok(MachineProfile {
        source: Some((path, true)),
        fields,
    })
}

fn open_profile(path: &Path) -> io::Result<File> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "machine profile must be a regular file",
        ));
    }
    File::open(path)
}

/// The runner's optional first-launch folder in the machine profile.
pub fn first_launch_dir() -> Result<Option<PathBuf>, String> {
    let profile = read_machine_profile(|name| std::env::var_os(name))?;
    match profile.get(KEY) {
        None => Ok(None),
        Some(ProfileValue::String(text)) => Ok((!text.is_empty()).then(|| PathBuf::from(text))),
        Some(_) => Err(profile.error(format!("{KEY} isn't a string"))),
    }
}

/// Resolve the machine test lock from the trusted profile and environment.
pub fn machine_test_lock(env: impl Fn(&str) -> Option<OsString>) -> Result<LockSpec, String> {
    read_machine_profile(&env)?.test_lock(env)
}

fn test_lock_settings(
    env: impl Fn(&str) -> Option<OsString>,
    profile: &MachineProfile,
) -> Result<LockSpec, String> {
    let required = match profile.get("test_lock_required") {
        None => false,
        Some(ProfileValue::Bool(required)) => *required,
        _ => return Err("profile test_lock_required: must be a boolean".into()),
    };
    let home = env("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let lock = profile
        .get("test_lock")
        .filter(|value| !matches!(value, ProfileValue::Null));
    let path = match lock {
        Some(ProfileValue::String(text)) => {
            if let Some(rest) = text.strip_prefix("~/") {
                home.as_ref()
                    .ok_or("profile test_lock: names ~/ with no absolute HOME")?
                    .join(rest)
            } else if Path::new(&text).is_absolute() {
                PathBuf::from(text)
            } else {
                return Err("profile test_lock: must be an absolute path".into());
            }
        }
        Some(_) => return Err("test_lock isn't a string".into()),
        None if required => return Err("profile test_lock: required but missing".into()),
        None => env("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home.map(|path| path.join(".local/state")))
            .ok_or("test_lock: no absolute XDG_STATE_HOME or HOME")?
            .join("mdkg/machine-tests.lock"),
    };
    let wait = profile
        .get("test_lock_wait_s")
        .filter(|value| !matches!(value, ProfileValue::Null));
    const WAIT_ERROR: &str = "profile test_lock_wait_s: must be a positive 32-bit count of seconds";
    let seconds = match wait {
        Some(ProfileValue::Number(value)) => value
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or(WAIT_ERROR)?,
        Some(_) => return Err(WAIT_ERROR.into()),
        None => 600,
    };
    let slots = profile
        .get("test_lock_slots")
        .filter(|value| !matches!(value, ProfileValue::Null));
    const SLOTS_ERROR: &str = "profile test_lock_slots: must be a whole number from 1 to 64";
    let count = match slots {
        Some(ProfileValue::Number(value)) => value
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=MAX_TEST_LOCK_SLOTS).contains(n))
            .ok_or(SLOTS_ERROR)?,
        Some(_) => return Err(SLOTS_ERROR.into()),
        None => 1,
    };
    Ok(LockSpec {
        path,
        wait: Duration::from_secs(u64::from(seconds)),
        slots: count,
        required,
        configured_path: lock.is_some(),
        configured_wait: wait.is_some(),
        configured_slots: slots.is_some(),
    })
}

fn parse_profile(text: &[u8]) -> Result<BTreeMap<String, ProfileValue>, String> {
    let mut reader = Reader { text, pos: 0 };
    reader.space();
    if !reader.eat(b'{') {
        return Err("not a JSON object".into());
    }
    let mut fields = BTreeMap::new();
    reader.space();
    if !reader.eat(b'}') {
        loop {
            reader.space();
            let name = reader.string()?;
            reader.space();
            if !reader.eat(b':') {
                return Err("expected ':'".into());
            }
            reader.space();
            let value = reader.value(0)?;
            if fields.insert(name, value).is_some() {
                return Err("duplicate profile key".into());
            }
            reader.space();
            if reader.eat(b',') {
                continue;
            }
            if reader.eat(b'}') {
                break;
            }
            return Err("expected ',' or '}'".into());
        }
    }
    reader.space();
    if reader.pos != text.len() {
        return Err("text after the object".into());
    }
    Ok(fields)
}

struct Reader<'a> {
    text: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let matched = self.peek() == Some(byte);
        if matched {
            self.pos += 1;
        }
        matched
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<ProfileValue, String> {
        if depth > 64 {
            return Err("nested too deeply".into());
        }
        match self.peek() {
            Some(b'"') => self.string().map(ProfileValue::String),
            Some(b'{') => self
                .nested(b'}', depth, true)
                .map(|()| ProfileValue::ObjectOrArray),
            Some(b'[') => self
                .nested(b']', depth, false)
                .map(|()| ProfileValue::ObjectOrArray),
            Some(b't') => self.word(b"true").map(|()| ProfileValue::Bool(true)),
            Some(b'f') => self.word(b"false").map(|()| ProfileValue::Bool(false)),
            Some(b'n') => self.word(b"null").map(|()| ProfileValue::Null),
            Some(b'-' | b'0'..=b'9') => self.number().map(ProfileValue::Number),
            _ => Err("expected a JSON value".into()),
        }
    }

    fn nested(&mut self, close: u8, depth: usize, object: bool) -> Result<(), String> {
        self.pos += 1;
        self.space();
        if self.eat(close) {
            return Ok(());
        }
        loop {
            self.space();
            if object {
                self.string()?;
                self.space();
                if !self.eat(b':') {
                    return Err("expected ':'".into());
                }
                self.space();
            }
            self.value(depth + 1)?;
            self.space();
            if self.eat(b',') {
                continue;
            }
            if self.eat(close) {
                return Ok(());
            }
            return Err("unclosed object or array".into());
        }
    }

    fn word(&mut self, word: &[u8]) -> Result<(), String> {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(())
        } else {
            Err("expected a JSON value".into())
        }
    }

    fn digits(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn number(&mut self) -> Result<String, String> {
        let start = self.pos;
        self.eat(b'-');
        if !self.eat(b'0') && !self.digits() {
            return Err("a malformed number".into());
        }
        if self.eat(b'.') && !self.digits() {
            return Err("a malformed fraction".into());
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if !self.digits() {
                return Err("a malformed exponent".into());
            }
        }
        std::str::from_utf8(&self.text[start..self.pos])
            .map(str::to_owned)
            .map_err(|_| "a number that isn't UTF-8".into())
    }

    fn string(&mut self) -> Result<String, String> {
        if !self.eat(b'"') {
            return Err("expected a string".into());
        }
        let mut out = String::new();
        loop {
            let rest = &self.text[self.pos..];
            let Some(end) = rest
                .iter()
                .position(|&b| b == b'"' || b == b'\\' || b < 0x20)
            else {
                return Err("an unclosed string".into());
            };
            out.push_str(
                std::str::from_utf8(&rest[..end]).map_err(|_| "a string that isn't UTF-8")?,
            );
            self.pos += end;
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let escaped = self.peek().ok_or("an unclosed string")?;
                    self.pos += 1;
                    match escaped {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.unicode()?),
                        _ => return Err("a bad escape".into()),
                    }
                }
                _ => return Err("a control character in a string".into()),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .text
            .get(self.pos..self.pos + 4)
            .ok_or("a bad \\u escape")?;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err("a bad \\u escape".into());
        }
        let digits = std::str::from_utf8(digits).map_err(|_| "a bad \\u escape")?;
        let value = u32::from_str_radix(digits, 16).map_err(|_| "a bad \\u escape")?;
        self.pos += 4;
        Ok(value)
    }

    fn unicode(&mut self) -> Result<char, String> {
        let first = self.hex4()?;
        let code = if (0xD800..0xDC00).contains(&first) {
            if !(self.eat(b'\\') && self.eat(b'u')) {
                return Err("a lone surrogate".into());
            }
            let second = self.hex4()?;
            if !(0xDC00..0xE000).contains(&second) {
                return Err("a lone surrogate".into());
            }
            0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
        } else {
            first
        };
        char::from_u32(code).ok_or_else(|| "a lone surrogate".into())
    }
}

#[cfg(test)]
mod tests {
    use super::{MachineProfile, ProfileValue, parse_profile, test_lock_settings};

    fn slots(text: &str) -> Result<(u32, bool), String> {
        let profile = MachineProfile {
            source: None,
            fields: parse_profile(text.as_bytes()).expect("valid JSON"),
        };
        test_lock_settings(|name| (name == "HOME").then(|| "/Users/u".into()), &profile)
            .map(|spec| (spec.slots, spec.configured_slots))
    }

    #[test]
    fn test_lock_slots_accepts_one_to_sixty_four_and_defaults_to_one() {
        assert_eq!(slots("{}"), Ok((1, false)));
        assert_eq!(slots(r#"{"test_lock_slots": null}"#), Ok((1, false)));
        for (text, n) in [("1", 1), ("3", 3), ("64", 64)] {
            assert_eq!(
                slots(&format!(r#"{{"test_lock_slots": {text}}}"#)),
                Ok((n, true))
            );
        }
        for bad in [
            "0",
            "-1",
            "1.5",
            "1e1",
            "65",
            "4294967296",
            "\"3\"",
            "true",
            "[3]",
        ] {
            assert_eq!(
                slots(&format!(r#"{{"test_lock_slots": {bad}}}"#)),
                Err("profile test_lock_slots: must be a whole number from 1 to 64".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn reads_scalar_values_and_validates_nested_json() {
        let text = concat!(
            "{\n",
            "  \"_machine\": \"a \\\"quoted\\\" note\",\n",
            "  \"build_jobs\": 4, \"ratio\": -1.5e3, \"on\": true, \"off\": null,\n",
            "  \"checks\": {\"max_concurrent\": 2, \"list\": [1, \"two\", {\"x\": []}]},\n",
            "  \"first_launch_dir\": \"/tmp/fl\\u00e9\"\n",
            "}"
        )
        .as_bytes();
        let fields = parse_profile(text).expect("valid profile");
        assert!(matches!(
            fields.get("first_launch_dir"),
            Some(ProfileValue::String(text)) if text == "/tmp/fl\u{e9}"
        ));
        assert!(matches!(
            fields.get("checks"),
            Some(ProfileValue::ObjectOrArray)
        ));
        assert!(!fields.contains_key("missing"));
        assert!(parse_profile(b"{}").expect("empty profile").is_empty());
    }

    #[test]
    fn refuses_malformed_and_non_object_json() {
        for bad in [
            &b"[]"[..],
            b"{\"a\": 1,}",
            b"{\"a\": 1} x",
            b"{\"a\": tru}",
            b"{\"a\": \"open}",
            b"{\"a\": [1, 2}",
            b"{\"a\" 1}",
        ] {
            assert!(
                parse_profile(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}
