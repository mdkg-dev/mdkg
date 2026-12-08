//! Tar archive ownership check: verifies that every member in a shipped
//! `.tar`, `.tar.gz`, or `.tgz` fixture carries zero/root ownership
//! (`uid == 0`, `gid == 0`, `uname` and `gname` empty or `"root"`),
//! including inside PAX extended headers (`x` and `g`), while resolving
//! PAX `size` overrides and failing closed on malformed or truncated streams.

use std::collections::BTreeSet;
use std::time::Duration;

use mdkg_session::bounded::run_bounded;

use super::LeakError;
use super::rules::Finding;

/// Rule id reported when a tar member carries non-root ownership metadata.
pub const RULE_NON_ROOT_OWNER: &str = "tar.non_root_owner";

/// Maximum uncompressed tar stream size inspected (64 MiB).
pub const MAX_TAR_BYTES: u64 = 64 << 20;

const BLOCK: usize = 512;
const GUNZIP_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether `path` names a tar or gzip-compressed tar archive.
pub fn is_tar_archive(path: &str) -> bool {
    path.ends_with(".tar") || path.ends_with(".tar.gz") || path.ends_with(".tgz")
}

/// Verifies ownership metadata on every member of the tar archive `bytes`
/// at `path`. Fails closed on corrupt, truncated, or unreadable archives.
pub fn scan_archive(path: &str, bytes: &[u8]) -> Result<Vec<Finding>, LeakError> {
    if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
        let tar_bytes = gunzip(path, bytes)?;
        scan_tar_bytes(path, &tar_bytes)
    } else {
        scan_tar_bytes(path, bytes)
    }
}

fn unreadable(path: &str, why: impl Into<String>) -> LeakError {
    LeakError::Unreadable {
        surface: path.to_owned(),
        why: why.into(),
    }
}

fn gunzip(path: &str, bytes: &[u8]) -> Result<Vec<u8>, LeakError> {
    let mut cmd = crate::check::command("gzip");
    cmd.env_clear().env("PATH", "/usr/bin:/bin").args(["-dc"]);
    let out = run_bounded(&mut cmd, Some(bytes), MAX_TAR_BYTES, GUNZIP_TIMEOUT)
        .map_err(|e| unreadable(path, format!("gzip -dc: {e}")))?;
    if !out.status.success() {
        return Err(unreadable(path, format!("gzip -dc exited {}", out.status)));
    }
    Ok(out.stdout)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeChange {
    Unchanged,
    Clear,
    Set(u64),
}

#[derive(Debug, Clone, Copy)]
struct PaxInfo {
    non_root_owner: bool,
    size_change: SizeChange,
}

/// Parses a raw uncompressed tar stream and reports every member whose
/// header or PAX extended header carries non-root uid/gid/uname/gname.
pub fn scan_tar_bytes(path: &str, tar: &[u8]) -> Result<Vec<Finding>, LeakError> {
    if tar.is_empty() || !tar.len().is_multiple_of(BLOCK) {
        return Err(unreadable(
            path,
            "tar archive is empty or not a multiple of 512 bytes",
        ));
    }
    let surface = format!("{path} (tar header)");
    let mut findings = BTreeSet::new();
    let mut offset = 0usize;
    let mut headers = 0usize;
    let mut real_members = 0usize;
    let mut saw_eoa = false;
    let mut pending_pax_x = false;
    let mut pending_gnu_long = false;
    let mut global_pax_size: Option<u64> = None;
    let mut next_pax_size = SizeChange::Unchanged;

    while offset < tar.len() {
        let header = &tar[offset..offset + BLOCK];
        if header.iter().all(|&b| b == 0) {
            if tar.len() - offset < 2 * BLOCK {
                return Err(unreadable(
                    path,
                    "truncated tar end-of-archive marker (expected at least two zero blocks)",
                ));
            }
            if tar[offset..].iter().any(|&b| b != 0) {
                return Err(unreadable(
                    path,
                    "unexpected non-zero bytes after end-of-archive marker",
                ));
            }
            saw_eoa = true;
            break;
        }
        verify_checksum(path, header)?;
        headers += 1;
        let uid = parse_tar_num(path, &header[108..116], "uid")?;
        let gid = parse_tar_num(path, &header[116..124], "gid")?;
        let header_size = parse_tar_num(path, &header[124..136], "size")?;
        let typeflag = header[156];
        let uname = nul_trimmed(&header[265..297]);
        let gname = nul_trimmed(&header[297..329]);

        if uid != 0 || gid != 0 || !is_root_name(uname) || !is_root_name(gname) {
            findings.insert(Finding {
                surface: surface.clone(),
                line: headers,
                rule: RULE_NON_ROOT_OWNER.to_owned(),
            });
        }

        let is_metadata = matches!(typeflag, b'x' | b'g' | b'L' | b'K');
        let effective_size = if is_metadata {
            header_size
        } else {
            match std::mem::replace(&mut next_pax_size, SizeChange::Unchanged) {
                SizeChange::Set(sz) => sz,
                SizeChange::Clear => header_size,
                SizeChange::Unchanged => global_pax_size.unwrap_or(header_size),
            }
        };

        let size_usize = usize::try_from(effective_size)
            .map_err(|_| unreadable(path, "tar member size overflows usize"))?;
        let data_start = offset + BLOCK;
        let data_end = data_start
            .checked_add(size_usize)
            .ok_or_else(|| unreadable(path, "tar member size overflow"))?;
        let padded_blocks = size_usize.div_ceil(BLOCK);
        let next = data_start
            .checked_add(
                padded_blocks
                    .checked_mul(BLOCK)
                    .ok_or_else(|| unreadable(path, "tar member padding overflow"))?,
            )
            .ok_or_else(|| unreadable(path, "tar offset overflow"))?;
        if next > tar.len() {
            return Err(unreadable(path, "truncated tar member payload"));
        }

        match typeflag {
            b'x' => {
                let pax = parse_pax_records(path, &tar[data_start..data_end])?;
                if pax.non_root_owner {
                    findings.insert(Finding {
                        surface: surface.clone(),
                        line: headers,
                        rule: RULE_NON_ROOT_OWNER.to_owned(),
                    });
                }
                match pax.size_change {
                    SizeChange::Set(sz) => next_pax_size = SizeChange::Set(sz),
                    SizeChange::Clear => next_pax_size = SizeChange::Clear,
                    SizeChange::Unchanged => {}
                }
                pending_pax_x = true;
            }
            b'g' => {
                let pax = parse_pax_records(path, &tar[data_start..data_end])?;
                if pax.non_root_owner {
                    findings.insert(Finding {
                        surface: surface.clone(),
                        line: headers,
                        rule: RULE_NON_ROOT_OWNER.to_owned(),
                    });
                }
                match pax.size_change {
                    SizeChange::Set(sz) => global_pax_size = Some(sz),
                    SizeChange::Clear => global_pax_size = None,
                    SizeChange::Unchanged => {}
                }
            }
            b'L' | b'K' => {
                pending_gnu_long = true;
            }
            _ => {
                pending_pax_x = false;
                pending_gnu_long = false;
                real_members += 1;
            }
        }

        offset = next;
    }

    if !saw_eoa {
        return Err(unreadable(
            path,
            "tar archive ended without two-block end-of-archive marker",
        ));
    }
    if pending_pax_x || pending_gnu_long {
        return Err(unreadable(
            path,
            "orphan tar metadata header without target member",
        ));
    }
    if real_members == 0 {
        return Err(unreadable(path, "tar archive contains no members"));
    }
    Ok(findings.into_iter().collect())
}

fn verify_checksum(path: &str, header: &[u8]) -> Result<(), LeakError> {
    let recorded = parse_octal(path, &header[148..156], "checksum")?;
    let mut unsigned: u64 = 0;
    let mut signed: i64 = 0;
    for (idx, &byte) in header.iter().enumerate() {
        let effective = if (148..156).contains(&idx) {
            b' '
        } else {
            byte
        };
        unsigned += u64::from(effective);
        signed += i64::from(effective as i8);
    }
    if recorded == unsigned || i64::try_from(recorded).ok() == Some(signed) {
        Ok(())
    } else {
        Err(unreadable(path, "invalid tar header checksum"))
    }
}

fn parse_tar_num(path: &str, field: &[u8], name: &str) -> Result<u64, LeakError> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256 positive integer encoding.
        if field[0] & 0x40 != 0 {
            return Err(unreadable(path, format!("negative tar {name} field")));
        }
        let mut value: u64 = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            if value > (u64::MAX >> 8) {
                return Err(unreadable(path, format!("tar {name} field overflow")));
            }
            value = (value << 8) | u64::from(byte);
        }
        return Ok(value);
    }
    parse_octal(path, field, name)
}

fn parse_octal(path: &str, field: &[u8], name: &str) -> Result<u64, LeakError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .map_err(|_| unreadable(path, format!("non-UTF-8 tar {name} field")))?
        .trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| unreadable(path, format!("invalid octal tar {name} field")))
}

fn nul_trimmed(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

fn is_root_name(name: &[u8]) -> bool {
    name.is_empty() || name == b"root"
}

/// Strictly parses POSIX PAX extended header records (`<len> <key>=<value>\n`),
/// reporting non-root owner overrides and any `size` override.
fn parse_pax_records(path: &str, payload: &[u8]) -> Result<PaxInfo, LeakError> {
    if payload.is_empty() {
        return Err(unreadable(path, "empty PAX extended header payload"));
    }
    let mut info = PaxInfo {
        non_root_owner: false,
        size_change: SizeChange::Unchanged,
    };
    let mut pos = 0usize;
    while pos < payload.len() {
        let Some(space_rel) = payload[pos..].iter().position(|&b| b == b' ') else {
            return Err(unreadable(path, "malformed PAX extended header record"));
        };
        let len_bytes = &payload[pos..pos + space_rel];
        if len_bytes.is_empty() || len_bytes[0] == b'0' || !len_bytes.iter().all(u8::is_ascii_digit)
        {
            return Err(unreadable(path, "invalid PAX record length"));
        }
        let len_text = std::str::from_utf8(len_bytes)
            .map_err(|_| unreadable(path, "non-UTF-8 PAX record length"))?;
        let record_len: usize = len_text
            .parse()
            .map_err(|_| unreadable(path, "invalid PAX record length"))?;
        let Some(record_end) = pos.checked_add(record_len) else {
            return Err(unreadable(path, "PAX record length overflow"));
        };
        if record_len <= space_rel + 2 || record_end > payload.len() {
            return Err(unreadable(
                path,
                "truncated or malformed PAX extended header record",
            ));
        }
        if payload[record_end - 1] != b'\n' {
            return Err(unreadable(
                path,
                "PAX extended header record missing trailing newline",
            ));
        }
        let body = &payload[pos + space_rel + 1..record_end - 1];
        let Some(eq) = body.iter().position(|&b| b == b'=') else {
            return Err(unreadable(
                path,
                "PAX extended header record missing '=' delimiter",
            ));
        };
        let key = &body[..eq];
        let val = &body[eq + 1..];
        let key_str = std::str::from_utf8(key)
            .map_err(|_| unreadable(path, "non-UTF-8 PAX extended header key"))?;
        if key_str.is_empty() || key_str.contains('\n') {
            return Err(unreadable(path, "invalid PAX extended header key"));
        }
        match key_str {
            "uid" | "gid" => {
                if val.is_empty() || !val.iter().all(u8::is_ascii_digit) {
                    return Err(unreadable(path, format!("invalid PAX {key_str} value")));
                }
                let text = std::str::from_utf8(val)
                    .map_err(|_| unreadable(path, format!("invalid PAX {key_str} value")))?;
                let parsed: u64 = text
                    .parse()
                    .map_err(|_| unreadable(path, format!("PAX {key_str} overflow")))?;
                if parsed != 0 {
                    info.non_root_owner = true;
                }
            }
            "uname" | "gname" if !is_root_name(val) => info.non_root_owner = true,
            "size" => {
                if val.is_empty() {
                    info.size_change = SizeChange::Clear;
                } else if !val.iter().all(u8::is_ascii_digit) {
                    return Err(unreadable(path, "invalid PAX size override"));
                } else {
                    let text = std::str::from_utf8(val)
                        .map_err(|_| unreadable(path, "invalid PAX size override"))?;
                    let parsed: u64 = text
                        .parse()
                        .map_err(|_| unreadable(path, "PAX size override overflow"))?;
                    info.size_change = SizeChange::Set(parsed);
                }
            }
            _ => {}
        }
        pos = record_end;
    }
    Ok(info)
}
