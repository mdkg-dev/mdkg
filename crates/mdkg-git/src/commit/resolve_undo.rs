//! The resolve-undo (REUC) records a named-path commit keeps, and the new
//! index it writes with them (docs/design/resolve-undo.md).
//!
//! gix decodes REUC but keeps its fields private and never writes it, so
//! the index bytes read under git's index lock are walked here by git's
//! own rules, their REUC decoded strictly, the conflict stages the commit
//! drops recorded as git's `record_resolve_undo` does, and the extension
//! written back after gix's entries with the trailing hash recomputed.
//! TREE, UNTR and FSMN are left out: git rebuilds each. Any other
//! extension refuses. Every refusal comes before anything is written.

use std::io::{self, Read as _};
use std::path::Path;

use gix::bstr::BStr;
use gix::index::entry::Stage;

use super::{Stopped, refused, unsupported};
use crate::{failure, status};

/// What the commit's first read of the index found, taken before the
/// commit changes its entries.
pub(super) struct FirstRead {
    /// Whether the reader's open found an index file.
    pub(super) present: bool,
    /// The checksum gix read from its trailer (`None`: all zeros, or no
    /// file).
    pub(super) checksum: Option<gix::ObjectId>,
    /// The entries gix decoded.
    pub(super) entries: usize,
}

/// A format failure the walk or the decoder confirmed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Malformed {
    /// The index outside its REUC data: a layout this doesn't write.
    Index(String),
    /// The REUC data, which git itself can't read either: committing with
    /// git would drop it, so this refuses, with no hand-off to git.
    ResolveUndo(String),
}

impl From<Malformed> for Stopped {
    fn from(malformed: Malformed) -> Stopped {
        match malformed {
            Malformed::Index(why) => unsupported(format!("a malformed index: {why}")),
            Malformed::ResolveUndo(why) => Stopped::Refused(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the index's resolve-undo data (REUC) is malformed: {why}; \
                     the index is left as it was, and nothing was committed"
                ),
            )),
        }
    }
}

/// One path's resolve-undo record: the mode and object of each of its
/// conflict stages 1, 2 and 3 (`None`: no such stage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) path: Vec<u8>,
    pub(super) slots: [Option<(u32, gix::ObjectId)>; 3],
}

/// A conflict entry a named path's update removed from the index.
pub(super) struct Dropped {
    pub(super) path: Vec<u8>,
    pub(super) stage: Stage,
    pub(super) mode: u32,
    pub(super) id: gix::ObjectId,
}

/// The index's own failure to read, at the reader's boundary, confirmed as
/// malformed bytes by this module's walk: `None` when the file isn't a
/// regular one, can't be read, or walks clean (the reader's refusal then
/// stands).
pub(super) fn confirm(index: &Path, hash: gix::hash::Kind) -> Option<Stopped> {
    let fd = status::admin_file(index).ok().flatten()?;
    let mut bytes = Vec::new();
    std::fs::File::from(fd).read_to_end(&mut bytes).ok()?;
    check(&bytes, hash).err().map(Stopped::from)
}

/// The malformed-REUC refusal for the index of `dir`'s checkout, read
/// whole as it is now, whatever its checksum or the config says: `None`
/// when its REUC data reads, or the index or its repository can't be
/// read (the outcome being screened then stands).
pub(super) fn screen(dir: &Path) -> Option<Stopped> {
    crate::children::without_spawn(|| {
        let checkout = crate::checkout_for(dir).ok()?;
        let hash = crate::objects::kept(&checkout.git_dir).ok()?.object_hash();
        let fd = status::admin_file(&checkout.git_dir.join("index"))
            .ok()
            .flatten()?;
        let mut bytes = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut bytes).ok()?;
        let (payload, _) = split(&bytes, hash).ok()?;
        resolve_undo(payload, hash).err().map(Stopped::from)
    })
    .ok()
    .flatten()
}

/// The whole of `bytes` as an index: its REUC data first, so malformed
/// REUC refuses whatever else is wrong, then the checksum when it has
/// one, then the walk.
fn check(bytes: &[u8], hash: gix::hash::Kind) -> Result<(), Malformed> {
    let (payload, trailer) = split(bytes, hash)?;
    resolve_undo(payload, hash)?;
    if trailer.iter().any(|b| *b != 0)
        && digest(payload, hash).is_none_or(|d| d.as_slice() != trailer)
    {
        return Err(Malformed::Index(
            "its checksum doesn't match its contents".into(),
        ));
    }
    walk(payload, hash, None).map(|_| ())
}

/// The records to keep, from `old`: the index's bytes read under git's
/// index lock (`None`: no index there). They must be the file the first
/// read decoded: present then as now, and with one checksum, its trailer's
/// and the hash of its payload. A changed file refuses, to be committed
/// again; a present index with no checksum is unsupported.
pub(super) fn kept(
    old: Option<&[u8]>,
    first: &FirstRead,
    hash: gix::hash::Kind,
) -> Result<Vec<Record>, Stopped> {
    let changed = || refused("the index changed while it was read; commit again");
    let Some(bytes) = old else {
        return if first.present {
            Err(changed())
        } else {
            Ok(Vec::new())
        };
    };
    if !first.present {
        return Err(changed());
    }
    let (payload, trailer) = split(bytes, hash)?;
    if trailer.iter().all(|b| *b == 0) {
        if first.checksum.is_some() {
            return Err(changed());
        }
        // No checksum ties it to the first read, but malformed REUC data
        // still refuses rather than going to git, which would drop it.
        resolve_undo(payload, hash)?;
        return Err(unsupported(
            "an index written without its checksum (index.skipHash or feature.manyFiles)",
        ));
    }
    let Some(checksum) = first.checksum else {
        return Err(changed());
    };
    let Some(digest) = digest(payload, hash) else {
        return Err(changed());
    };
    if digest.as_slice() != trailer || digest != checksum {
        return Err(changed());
    }
    let records = resolve_undo(payload, hash)?;
    walk(payload, hash, Some(first.entries))?;
    Ok(records)
}

/// Each dropped conflict stage set in its path's record, as git's
/// `record_resolve_undo` does: slot N takes stage N's mode and object, and
/// a slot no dropped stage names keeps the record's value (zero in a new
/// record). A stage of mode zero empties its slot: no object is written
/// for it, and a record with every slot empty is dropped. The walk has
/// already refused any raw mode gix would change; a mode outside git's
/// set is unsupported here too. Records stay sorted by path.
pub(super) fn record(records: &mut Vec<Record>, dropped: &[Dropped]) -> Result<(), Stopped> {
    for drop in dropped {
        if !matches!(drop.mode, 0 | 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            return Err(unsupported(format!(
                "{:?}: a conflict stage of mode {:o}",
                BStr::new(&drop.path),
                drop.mode
            )));
        }
        let slot = match drop.stage {
            Stage::Base => 0,
            Stage::Ours => 1,
            Stage::Theirs => 2,
            Stage::Unconflicted => continue,
        };
        let at = match records.binary_search_by(|r| r.path.as_slice().cmp(&drop.path)) {
            Ok(at) => at,
            Err(at) => {
                records.insert(
                    at,
                    Record {
                        path: drop.path.clone(),
                        slots: [None; 3],
                    },
                );
                at
            }
        };
        records[at].slots[slot] = (drop.mode != 0).then_some((drop.mode, drop.id));
    }
    // A record left with no stage isn't written: git's own reader refuses
    // the whole extension when one of three zeros comes last.
    records.retain(|r| r.slots.iter().any(Option::is_some));
    Ok(())
}

/// `index` as git's index file: gix's header and entries (no tree cache,
/// no end-of-index entry), then `records` as a REUC extension when there
/// are any, then the checksum of it all.
pub(super) fn encode_index(
    index: &gix::index::File,
    records: &[Record],
    hash: gix::hash::Kind,
) -> Result<Vec<u8>, Stopped> {
    let options = gix::index::write::Options {
        // The tree cache would name trees this commit replaced.
        extensions: gix::index::write::Extensions::Given {
            tree_cache: false,
            end_of_index_entry: false,
        },
        skip_hash: false,
    };
    let state: &gix::index::State = index;
    let mut out = Vec::new();
    state
        .write_to(&mut out, options)
        .map_err(|e| failure(format!("the index can't be encoded: {e}")))?;
    if !records.is_empty() {
        let data = encode(records);
        let Ok(size) = u32::try_from(data.len()) else {
            return Err(unsupported("resolve-undo data too large for its extension"));
        };
        out.extend_from_slice(b"REUC");
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&data);
    }
    let Some(digest) = digest(&out, hash) else {
        return Err(Stopped::Refused(failure(
            "the index's checksum can't be computed",
        )));
    };
    out.extend_from_slice(digest.as_slice());
    Ok(out)
}

/// `bytes` split into its payload and its trailing checksum.
fn split(bytes: &[u8], hash: gix::hash::Kind) -> Result<(&[u8], &[u8]), Malformed> {
    match bytes.len().checked_sub(hash.len_in_bytes()) {
        Some(at) if at >= 12 => Ok(bytes.split_at(at)),
        _ => Err(Malformed::Index(
            "shorter than a header and checksum".into(),
        )),
    }
}

fn digest(data: &[u8], hash: gix::hash::Kind) -> Option<gix::ObjectId> {
    let mut hasher = gix::hash::hasher(hash);
    hasher.update(data);
    hasher.try_finalize().ok()
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Each extension of an index, by its signature: its data.
pub(super) type Extensions<'a> = Vec<(&'a [u8], &'a [u8])>;

/// The extensions of `payload` (an index less its checksum), walked by
/// git's rules for versions 2 and 3: the header (its entry count
/// `entries`, when given), each entry and each extension, refusing what
/// this doesn't write. Its first failure is the one answered. REUC data
/// is read, and its damage refused, by [`resolve_undo`] alone, which every
/// caller runs first.
pub(super) fn walk(
    payload: &[u8],
    hash: gix::hash::Kind,
    entries: Option<usize>,
) -> Result<Extensions<'_>, Malformed> {
    let bad = |why: String| Malformed::Index(why);
    let mut failed: Option<Malformed> = None;
    fn first(failed: &mut Option<Malformed>, why: String) {
        failed.get_or_insert(Malformed::Index(why));
    }
    if payload.get(..4) != Some(b"DIRC".as_slice()) {
        return Err(bad("no DIRC signature".into()));
    }
    let (Some(version), Some(count)) = (be32(payload, 4), be32(payload, 8)) else {
        return Err(bad("shorter than its header".into()));
    };
    if version != 2 && version != 3 {
        return Err(bad(format!("version {version}")));
    }
    let count = count as usize;
    if let Some(read) = entries
        && read != count
    {
        first(
            &mut failed,
            format!("its header counts {count} entries, but {read} were read"),
        );
    }
    let mut at = 12;
    for _ in 0..count {
        // 40 bytes of stat data (the mode at 24), the object name, then
        // the flags.
        let flags_at = at + 40 + hash.len_in_bytes();
        let (Some(mode), Some(flags)) = (be32(payload, at + 24), be16(payload, flags_at)) else {
            return Err(failed.unwrap_or_else(|| bad("an entry runs past the end".into())));
        };
        let mut name_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            if version == 2 {
                first(&mut failed, "an extended entry in a version 2 index".into());
            }
            name_at += 2;
        }
        let mut len = usize::from(flags & 0x0fff);
        if len == 0x0fff {
            first(
                &mut failed,
                "a name of 4095 bytes or more, which the pinned gix reader misreads".into(),
            );
            // git's rule at the sentinel: the name ends at its NUL.
            let Some(nul) = payload
                .get(name_at..)
                .and_then(|rest| rest.iter().position(|b| *b == 0))
            else {
                return Err(failed.unwrap_or_else(|| bad("an entry runs past the end".into())));
            };
            len = nul;
        }
        if len == 0 {
            first(&mut failed, "an entry with an empty name".into());
        }
        // gix keeps only the mode bits it knows, so any other mode would
        // be written back changed.
        if !matches!(mode, 0 | 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            first(&mut failed, format!("an entry of mode {mode:o}"));
        }
        // git's size: counted from the entry's first byte, the name and
        // 1 to 8 NULs, to a multiple of 8.
        let next = at + ((name_at - at + len + 8) & !7);
        let Some(entry) = payload.get(name_at..next) else {
            return Err(failed.unwrap_or_else(|| bad("an entry runs past the end".into())));
        };
        let (name, padding) = entry.split_at(len);
        if name.contains(&0) {
            first(
                &mut failed,
                "an entry's name is shorter than its length field".into(),
            );
        }
        if padding.iter().any(|b| *b != 0) {
            first(
                &mut failed,
                format!(
                    "the entry {:?} runs past its length field, or its padding isn't zero",
                    BStr::new(name)
                ),
            );
        }
        at = next;
    }
    let mut extensions: Extensions<'_> = Vec::new();
    while at < payload.len() {
        let (Some(signature), Some(size)) = (payload.get(at..at + 4), be32(payload, at + 4)) else {
            first(&mut failed, "bytes after the last extension".into());
            break;
        };
        let start = at + 8;
        let Some(end) = start
            .checked_add(size as usize)
            .filter(|end| *end <= payload.len())
        else {
            first(
                &mut failed,
                format!("the {:?} extension runs past the end", BStr::new(signature)),
            );
            break;
        };
        match signature {
            b"REUC" | b"TREE" | b"UNTR" | b"FSMN" | b"EOIE" | b"IEOT" => {
                extensions.push((signature, &payload[start..end]));
            }
            _ => first(
                &mut failed,
                format!(
                    "the extension {:?}, which this doesn't write",
                    BStr::new(signature)
                ),
            ),
        }
        at = end;
    }
    match failed {
        None => Ok(extensions),
        Some(failure) => Err(failure),
    }
}

/// Where an index's REUC extension is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Located<'a> {
    Found(&'a [u8]),
    Absent,
    /// There, but cut short or there twice.
    Damaged(&'static str),
}

/// The one parse of an index's REUC data, for every index version (2, 3
/// and 4) and whatever its checksum or the config: the extension found by
/// the entries' and extensions' sizes alone ([`locate`]), then decoded.
/// Any REUC that can't be read in full, cut short anywhere, its size past
/// the end, an object name of the wrong length or a malformed record, is
/// [`Malformed::ResolveUndo`]: the refusal, never a hand-off to git. An
/// index whose entries can't be sized has no REUC this can find; git
/// can't read that index either.
pub(super) fn resolve_undo(
    payload: &[u8],
    hash: gix::hash::Kind,
) -> Result<Vec<Record>, Malformed> {
    match locate(payload, hash) {
        Located::Found(data) => decode(data, hash),
        Located::Absent => Ok(Vec::new()),
        Located::Damaged(why) => Err(Malformed::ResolveUndo(why.into())),
    }
}

/// The REUC extension of `payload`, found by git's sizes alone and no
/// other check: each entry (versions 2 and 3 by the name length and
/// padding, the 0xFFF sentinel by its NUL; version 4 by the prefix varint
/// and the NUL after the name's suffix), then each extension's header. A
/// header that is cut short and begins as REUC's does, or a REUC that runs
/// past the end, is damaged REUC.
pub(super) fn locate(payload: &[u8], hash: gix::hash::Kind) -> Located<'_> {
    let (Some(b"DIRC"), Some(version), Some(count)) =
        (payload.get(..4), be32(payload, 4), be32(payload, 8))
    else {
        return Located::Absent;
    };
    if !(2..=4).contains(&version) {
        return Located::Absent;
    }
    let nul_from = |at: usize| payload.get(at..)?.iter().position(|b| *b == 0);
    let mut at = 12;
    for _ in 0..count {
        let flags_at = at + 40 + hash.len_in_bytes();
        let Some(flags) = be16(payload, flags_at) else {
            return Located::Absent;
        };
        let mut name_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            name_at += 2;
        }
        at = if version == 4 {
            let Some(varint) = payload
                .get(name_at..)
                .and_then(|rest| rest.iter().position(|b| b & 0x80 == 0))
            else {
                return Located::Absent;
            };
            let suffix_at = name_at + varint + 1;
            let Some(nul) = nul_from(suffix_at) else {
                return Located::Absent;
            };
            suffix_at + nul + 1
        } else {
            let mut len = usize::from(flags & 0x0fff);
            if len == 0x0fff {
                let Some(nul) = nul_from(name_at) else {
                    return Located::Absent;
                };
                len = nul;
            }
            at + ((name_at - at + len + 8) & !7)
        };
        if at > payload.len() {
            return Located::Absent;
        }
    }
    let mut found = None;
    while at < payload.len() {
        let rest = &payload[at..];
        let (Some(signature), Some(size)) = (rest.get(..4), be32(rest, 4)) else {
            let begun = rest.len().min(4);
            if rest[..begun] == b"REUC"[..begun] {
                return Located::Damaged("its extension header is cut short");
            }
            break;
        };
        let end = (at + 8)
            .checked_add(size as usize)
            .filter(|end| *end <= payload.len());
        if signature == b"REUC" {
            let Some(end) = end else {
                return Located::Damaged("its extension runs past the end of the index");
            };
            if found.is_some() {
                return Located::Damaged("the index holds two of it");
            }
            found = Some(&payload[at + 8..end]);
            at = end;
        } else {
            let Some(end) = end else { break };
            at = end;
        }
    }
    found.map_or(Located::Absent, Located::Found)
}

/// The bytes up to the next NUL, and the rest after it.
fn until_nul(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = data.iter().position(|b| *b == 0)?;
    Some((&data[..at], &data[at + 1..]))
}

/// REUC `data`, read strictly so a record kept is written back byte for
/// byte: repository-relative paths in strictly rising byte order, git's
/// canonical modes (`0` for no stage), at least one stage a record (git's
/// reader refuses the whole extension when a record of three zeros comes
/// last).
pub(super) fn decode(data: &[u8], hash: gix::hash::Kind) -> Result<Vec<Record>, Malformed> {
    let bad = |why: String| Malformed::ResolveUndo(why);
    let mut records: Vec<Record> = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let Some((path, after)) = until_nul(rest) else {
            return Err(bad("a path with no end".into()));
        };
        rest = after;
        if let Some(why) = path_refusal(path) {
            return Err(bad(format!("the path {:?} {why}", BStr::new(path))));
        }
        if records.last().is_some_and(|r| r.path.as_slice() >= path) {
            return Err(bad(format!(
                "the path {:?} is out of order or there twice",
                BStr::new(path)
            )));
        }
        let mut modes = [None; 3];
        for mode in &mut modes {
            let Some((token, after)) = until_nul(rest) else {
                return Err(bad(format!("{:?}: a mode with no end", BStr::new(path))));
            };
            rest = after;
            *mode = match token {
                b"0" => None,
                b"100644" => Some(0o100644),
                b"100755" => Some(0o100755),
                b"120000" => Some(0o120000),
                b"160000" => Some(0o160000),
                _ => {
                    return Err(bad(format!(
                        "{:?}: the mode {:?} isn't 0, 100644, 100755, 120000 or 160000",
                        BStr::new(path),
                        BStr::new(token)
                    )));
                }
            };
        }
        if modes.iter().all(Option::is_none) {
            return Err(bad(format!(
                "{:?}: a record with no stage",
                BStr::new(path)
            )));
        }
        let mut slots = [None; 3];
        for (slot, mode) in slots.iter_mut().zip(modes) {
            let Some(mode) = mode else { continue };
            let len = hash.len_in_bytes();
            let Some(id) = rest.get(..len) else {
                return Err(bad(format!(
                    "{:?}: an object name cut short",
                    BStr::new(path)
                )));
            };
            let Ok(id) = gix::ObjectId::try_from(id) else {
                return Err(bad(format!(
                    "{:?}: an object name cut short",
                    BStr::new(path)
                )));
            };
            rest = &rest[len..];
            *slot = Some((mode, id));
        }
        records.push(Record {
            path: path.to_vec(),
            slots,
        });
    }
    Ok(records)
}

/// Why `path` isn't a repository-relative path git would record: empty,
/// rooted, a trailing `/`, an empty, `.` or `..` component, or a `.git`
/// component in any case (the named-path rule, `check_spelling`).
fn path_refusal(path: &[u8]) -> Option<&'static str> {
    if path.is_empty() {
        return Some("is empty");
    }
    if path.starts_with(b"/") {
        return Some("is rooted");
    }
    for segment in path.split(|b| *b == b'/') {
        match segment {
            b"" => return Some("has an empty component"),
            b"." | b".." => return Some("has a . or .. component"),
            s if s.eq_ignore_ascii_case(b".git") => return Some("has a .git component"),
            _ => {}
        }
    }
    None
}

/// `records` as REUC data, git's way: each mode in `%o`, `0` for none.
fn encode(records: &[Record]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        out.extend_from_slice(&record.path);
        out.push(0);
        for slot in &record.slots {
            match slot {
                Some((mode, _)) => out.extend_from_slice(format!("{mode:o}").as_bytes()),
                None => out.push(b'0'),
            }
            out.push(0);
        }
        for (_, id) in record.slots.iter().flatten() {
            out.extend_from_slice(id.as_slice());
        }
    }
    out
}

#[cfg(test)]
mod tests;
