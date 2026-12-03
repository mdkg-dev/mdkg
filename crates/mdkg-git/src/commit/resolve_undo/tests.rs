//! The walk, the REUC decoder and encoder, the record merge and the
//! lock-time tie, on index bytes built here by git's format
//! (gitformat-index). The end-to-end cases, on indexes git writes, are in
//! `commit/tests.rs`.

use super::*;

const SHA1: gix::hash::Kind = gix::hash::Kind::Sha1;

/// One version 2 or 3 entry, all zeros but its flags and name: `field` is
/// the flags' name length, `stored` the name written, padded by git's
/// rule for `stored`'s own length.
fn entry(field: u16, stored: &[u8], extended: bool) -> Vec<u8> {
    let mut out = vec![0u8; 40 + SHA1.len_in_bytes()];
    let flags = field | if extended { 0x4000 } else { 0 };
    out.extend_from_slice(&flags.to_be_bytes());
    if extended {
        out.extend_from_slice(&[0, 0]);
    }
    out.extend_from_slice(stored);
    let size = (out.len() + 8) & !7;
    out.resize(size, 0);
    out
}

fn named(name: &str) -> Vec<u8> {
    entry(name.len() as u16, name.as_bytes(), false)
}

/// An index payload (no checksum): the header, `entries` and each
/// extension.
fn payload(version: u32, entries: &[Vec<u8>], extensions: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = b"DIRC".to_vec();
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        out.extend_from_slice(entry);
    }
    for (signature, data) in extensions {
        out.extend_from_slice(*signature);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// `payload` with its checksum.
fn sealed(payload: &[u8]) -> Vec<u8> {
    let mut out = payload.to_vec();
    out.extend_from_slice(digest(payload, SHA1).unwrap().as_slice());
    out
}

fn oid(byte: u8) -> gix::ObjectId {
    gix::ObjectId::try_from([byte; 20].as_slice()).unwrap()
}

/// REUC data as git writes it, one record per `(path, modes, ids)`.
fn reuc_data(records: &[(&[u8], [&str; 3], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, modes, ids) in records {
        out.extend_from_slice(path);
        out.push(0);
        for mode in modes {
            out.extend_from_slice(mode.as_bytes());
            out.push(0);
        }
        for byte in *ids {
            out.extend_from_slice(&[*byte; 20]);
        }
    }
    out
}

fn index_refusal(result: Result<Extensions<'_>, Malformed>) -> String {
    match result {
        Err(Malformed::Index(why)) => why,
        other => panic!("not an index refusal: {other:?}"),
    }
}

fn reuc_refusal(data: &[u8]) -> String {
    match decode(data, SHA1) {
        Err(Malformed::ResolveUndo(why)) => why,
        other => panic!("not a REUC refusal: {other:?}"),
    }
}

#[test]
fn the_walk_keeps_each_known_extension_and_finds_reuc() {
    let data = reuc_data(&[(b"f", ["100644", "100644", "100644"], &[1, 2, 3])]);
    let bytes = payload(
        3,
        &[named("a"), entry(1, b"h", true), named("z/long-name.md")],
        &[
            (b"TREE", vec![1, 2]),
            (b"REUC", data.clone()),
            (b"UNTR", vec![]),
            (b"FSMN", vec![3]),
            (b"IEOT", vec![4]),
            (b"EOIE", vec![5]),
        ],
    );
    let extensions = walk(&bytes, SHA1, Some(3)).unwrap();
    let signatures: Vec<&[u8]> = extensions.iter().map(|(s, _)| *s).collect();
    assert_eq!(
        signatures,
        [b"TREE", b"REUC", b"UNTR", b"FSMN", b"IEOT", b"EOIE"].map(|s| s.as_slice())
    );
    assert_eq!(
        resolve_undo(&bytes, SHA1).unwrap(),
        decode(&data, SHA1).unwrap()
    );
    // A zero-size REUC, as `git checkout -m` leaves it, is no records.
    let empty = payload(2, &[named("a")], &[(b"REUC", vec![])]);
    walk(&empty, SHA1, Some(1)).unwrap();
    assert_eq!(resolve_undo(&empty, SHA1).unwrap(), []);
}

#[test]
fn the_walk_refuses_each_entry_git_s_rule_refuses() {
    // The same-boundary case: a field of 2 over the stored `abc` ends where
    // `abc` does, so only the rule tells gix's `ab` from the walk's.
    let why = index_refusal(walk(
        &payload(2, &[entry(2, b"abc", false)], &[]),
        SHA1,
        None,
    ));
    assert!(why.contains("runs past its length field"), "{why}");
    // A field longer than the name stored.
    let why = index_refusal(walk(
        &payload(2, &[entry(3, b"ab", false)], &[]),
        SHA1,
        None,
    ));
    assert!(why.contains("shorter than its length field"), "{why}");
    // B5: an ordinary entry with an empty name.
    let why = index_refusal(walk(&payload(2, &[entry(0, b"", false)], &[]), SHA1, None));
    assert!(why.contains("empty name"), "{why}");
    // B1: the 0xFFF sentinel, which the pinned gix misreads.
    let long = vec![b'n'; 0x1000];
    let why = index_refusal(walk(
        &payload(2, &[entry(0x0fff, &long, false)], &[]),
        SHA1,
        None,
    ));
    assert!(why.contains("4095"), "{why}");
    // The extended bit in version 2.
    let why = index_refusal(walk(&payload(2, &[entry(1, b"h", true)], &[]), SHA1, None));
    assert!(why.contains("version 2"), "{why}");
    // Padding that isn't zero.
    let mut padded = named("a");
    *padded.last_mut().unwrap() = 1;
    let why = index_refusal(walk(&payload(2, &[padded], &[]), SHA1, None));
    assert!(why.contains("padding"), "{why}");
    // An entry cut short, a header counting more than were read, version 4.
    let mut cut = payload(2, &[named("a")], &[]);
    cut.truncate(cut.len() - 1);
    assert!(index_refusal(walk(&cut, SHA1, None)).contains("past the end"));
    let why = index_refusal(walk(&payload(2, &[named("a")], &[]), SHA1, Some(2)));
    assert!(why.contains("counts 1 entries, but 2"), "{why}");
    assert!(index_refusal(walk(&payload(4, &[], &[]), SHA1, None)).contains("version 4"));
    assert!(index_refusal(walk(b"DIRX\0\0\0\x02\0\0\0\0", SHA1, None)).contains("DIRC"));
}

#[test]
fn the_walk_refuses_each_extension_it_does_not_write() {
    for signature in [b"link", b"sdir", b"ABCD"] {
        let why = index_refusal(walk(
            &payload(2, &[named("a")], &[(signature, vec![])]),
            SHA1,
            None,
        ));
        assert!(why.contains("doesn't write"), "{why}");
    }
    // An extension that runs past the end: TREE is the index's, REUC its own.
    let mut long_tree = payload(2, &[named("a")], &[(b"TREE", vec![0; 4])]);
    let at = long_tree.len() - 8;
    long_tree[at..at + 4].copy_from_slice(&9u32.to_be_bytes());
    assert!(index_refusal(walk(&long_tree, SHA1, None)).contains("runs past the end"));
    let mut long_reuc = payload(2, &[named("a")], &[(b"REUC", vec![0; 4])]);
    let at = long_reuc.len() - 8;
    long_reuc[at..at + 4].copy_from_slice(&9u32.to_be_bytes());
    assert!(matches!(
        resolve_undo(&long_reuc, SHA1),
        Err(Malformed::ResolveUndo(why)) if why.contains("past the end")
    ));
    let two = payload(2, &[named("a")], &[(b"REUC", vec![]), (b"REUC", vec![])]);
    assert!(matches!(
        resolve_undo(&two, SHA1),
        Err(Malformed::ResolveUndo(_))
    ));
    // Fewer than an extension header's bytes after the last extension.
    let mut tail = payload(2, &[named("a")], &[]);
    tail.extend_from_slice(b"TRE");
    assert!(index_refusal(walk(&tail, SHA1, None)).contains("after the last extension"));
}

/// V2 F4: an entry whose raw mode gix would change refuses; mode zero,
/// which gix keeps, doesn't.
#[test]
fn the_walk_refuses_a_raw_mode_gix_would_change() {
    let mut odd = named("a");
    odd[24..28].copy_from_slice(&0o100664u32.to_be_bytes());
    let why = index_refusal(walk(&payload(2, &[odd], &[]), SHA1, None));
    assert!(why.contains("mode 100664"), "{why}");
    for mode in [0u32, 0o100644, 0o100755, 0o120000] {
        let mut entry = named("a");
        entry[24..28].copy_from_slice(&mode.to_be_bytes());
        assert!(
            walk(&payload(2, &[entry], &[]), SHA1, None).is_ok(),
            "{mode:o}"
        );
    }
}

/// F2: malformed REUC data refuses, never handed to git, wherever the
/// walk meets it: a REUC header cut short, or behind (and before) a
/// failure of the index's own.
#[test]
fn malformed_reuc_refuses_ahead_of_any_index_failure() {
    let reuc_failure = |bytes: &[u8]| match resolve_undo(bytes, SHA1) {
        Err(Malformed::ResolveUndo(why)) => why,
        other => panic!("not a REUC refusal: {other:?}"),
    };
    let mut cut = payload(2, &[named("a")], &[]);
    cut.extend_from_slice(b"REUC\0\0");
    assert!(reuc_failure(&cut).contains("header is cut short"));
    let bad = b"f\0".to_vec();
    let behind = payload(
        2,
        &[named("a")],
        &[(b"ABCD", vec![]), (b"REUC", bad.clone())],
    );
    assert!(reuc_failure(&behind).contains("a mode with no end"));
    let mut before = payload(2, &[named("a")], &[(b"REUC", bad), (b"TREE", vec![0; 4])]);
    let at = before.len() - 8;
    before[at..at + 4].copy_from_slice(&9u32.to_be_bytes());
    assert!(reuc_failure(&before).contains("a mode with no end"));
    // V2 F2: behind an entry failure the walk can still size (the 0xFFF
    // sentinel, an empty name, a mode gix would change), and under a
    // checksum it no longer matches.
    let long = vec![b'n'; 0x1000];
    let mut odd = named("b");
    odd[24..28].copy_from_slice(&0o100664u32.to_be_bytes());
    for entry in [entry(0x0fff, &long, false), entry(0, b"", false), odd] {
        let bytes = payload(2, &[entry], &[(b"REUC", b"f\0".to_vec())]);
        assert!(reuc_failure(&bytes).contains("a mode with no end"));
    }
    let mut stale = sealed(&payload(2, &[named("a")], &[(b"REUC", b"f\0".to_vec())]));
    let at = stale.len() - 1;
    stale[at] ^= 1;
    assert!(matches!(
        check(&stale, SHA1),
        Err(Malformed::ResolveUndo(_))
    ));
    // Well-formed REUC behind an unknown extension: still unsupported.
    let good = reuc_data(&[(b"f", ["100644", "0", "0"], &[1])]);
    let unknown = payload(2, &[named("a")], &[(b"ABCD", vec![]), (b"REUC", good)]);
    assert!(index_refusal(walk(&unknown, SHA1, None)).contains("doesn't write"));
}

#[test]
fn reuc_round_trips_byte_for_byte() {
    let data = reuc_data(&[
        (b"a", ["0", "100644", "100755"], &[2, 3]),
        (b"lib/m\xffx", ["120000", "0", "0"], &[4]),
        (b"sub", ["160000", "160000", "160000"], &[5, 6, 7]),
    ]);
    let records = decode(&data, SHA1).unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].slots[0], None);
    assert_eq!(records[1].path, b"lib/m\xffx");
    assert_eq!(records[2].slots[2], Some((0o160000, oid(7))));
    assert_eq!(encode(&records), data);
}

#[test]
fn reuc_refuses_bad_paths_modes_and_records() {
    let one = |path: &[u8], modes: [&str; 3], ids: &[u8]| reuc_data(&[(path, modes, ids)]);
    let mode = ["100644", "0", "0"];
    for path in [
        b"".as_slice(),
        b"/f",
        b"a//b",
        b"a/",
        b"./a",
        b"a/../b",
        b".git/config",
        b"x/.GIT/y",
        b".Git",
    ] {
        let why = reuc_refusal(&one(path, mode, &[1]));
        assert!(why.contains("the path"), "{path:?}: {why}");
    }
    // B4: a slot's token is exactly `0` or a canonical mode.
    for modes in [
        ["100644", "00", "0"],
        ["0100644", "0", "0"],
        ["644", "0", "0"],
        ["100664", "0", "0"],
        ["", "0", "0"],
        ["40000", "0", "0"],
    ] {
        let ids: &[u8] = if modes[0] == "00" { &[1] } else { &[] };
        let why = reuc_refusal(&one(b"f", modes, ids));
        assert!(why.contains("isn't 0, 100644"), "{modes:?}: {why}");
    }
    // Three zeros: git's own reader refuses the whole extension when such
    // a record comes last (V2 F1).
    assert!(reuc_refusal(&one(b"f", ["0", "0", "0"], &[])).contains("no stage"));
    let mut cut = one(b"f", mode, &[1]);
    cut.pop();
    assert!(reuc_refusal(&cut).contains("cut short"));
    let mut extra = one(b"f", mode, &[1]);
    extra.push(b'x');
    assert!(reuc_refusal(&extra).contains("no end"));
    let out_of_order = reuc_data(&[(b"b", mode, &[1]), (b"a", mode, &[1])]);
    assert!(reuc_refusal(&out_of_order).contains("out of order"));
    let twice = reuc_data(&[(b"a", mode, &[1]), (b"a", mode, &[1])]);
    assert!(reuc_refusal(&twice).contains("out of order or there twice"));
}

#[test]
fn a_dropped_stage_sets_only_its_own_slot() {
    let mut records = vec![
        Record {
            path: b"b".to_vec(),
            slots: [Some((0o100644, oid(1))), Some((0o100644, oid(2))), None],
        },
        Record {
            path: b"d".to_vec(),
            slots: [None, None, Some((0o100644, oid(9)))],
        },
    ];
    let drop = |path: &[u8], stage, byte| Dropped {
        path: path.to_vec(),
        stage,
        mode: 0o100755,
        id: oid(byte),
    };
    record(
        &mut records,
        &[
            drop(b"b", Stage::Ours, 5),
            drop(b"b", Stage::Theirs, 6),
            drop(b"c", Stage::Base, 7),
            drop(b"a", Stage::Unconflicted, 8),
        ],
    )
    .unwrap();
    let paths: Vec<&[u8]> = records.iter().map(|r| r.path.as_slice()).collect();
    assert_eq!(paths, [b"b".as_slice(), b"c", b"d"]);
    assert_eq!(
        records[0].slots,
        [
            Some((0o100644, oid(1))),
            Some((0o100755, oid(5))),
            Some((0o100755, oid(6)))
        ]
    );
    assert_eq!(records[1].slots, [Some((0o100755, oid(7))), None, None]);
    assert_eq!(records[2].slots, [None, None, Some((0o100644, oid(9)))]);
    // F1: a stage of mode zero empties its slot and writes no object,
    // so the record after it still reads.
    let zero = Dropped {
        path: b"b".to_vec(),
        stage: Stage::Base,
        mode: 0,
        id: oid(3),
    };
    record(&mut records, &[zero]).unwrap();
    assert_eq!(records[0].slots[0], None);
    let encoded = encode(&records);
    assert_eq!(decode(&encoded, SHA1).unwrap(), records);
    // A mode gix can't hand back as git read it is unsupported.
    let odd = Dropped {
        path: b"e".to_vec(),
        stage: Stage::Ours,
        mode: 0o040000,
        id: oid(4),
    };
    assert!(matches!(
        record(&mut records, &[odd]),
        Err(Stopped::Unsupported(_))
    ));
    // V2 F1: stages all of mode zero leave no record, new or old.
    let zero_at = |path: &[u8], stage| Dropped {
        path: path.to_vec(),
        stage,
        mode: 0,
        id: oid(1),
    };
    record(
        &mut records,
        &[
            zero_at(b"a", Stage::Base),
            zero_at(b"a", Stage::Ours),
            zero_at(b"a", Stage::Theirs),
            zero_at(b"d", Stage::Theirs),
        ],
    )
    .unwrap();
    let paths: Vec<&[u8]> = records.iter().map(|r| r.path.as_slice()).collect();
    assert_eq!(paths, [b"b".as_slice(), b"c"]);
}

#[test]
fn the_index_under_the_lock_must_be_the_one_first_read() {
    let data = reuc_data(&[(b"f", ["100644", "100644", "100644"], &[1, 2, 3])]);
    let bytes = sealed(&payload(2, &[named("a")], &[(b"REUC", data)]));
    let checksum = gix::ObjectId::try_from(&bytes[bytes.len() - 20..]).unwrap();
    let read = |present, checksum| FirstRead {
        present,
        checksum,
        entries: 1,
    };
    let records = kept(Some(&bytes), &read(true, Some(checksum)), SHA1).unwrap();
    assert_eq!(records[0].path, b"f");
    let changed = |result: Result<Vec<Record>, Stopped>| match result {
        Err(Stopped::Refused(e)) => assert!(e.to_string().contains("changed"), "{e}"),
        other => panic!("not refused as changed: {other:?}"),
    };
    // B2: presence at the first read must be presence under the lock.
    changed(kept(None, &read(true, Some(checksum)), SHA1));
    changed(kept(Some(&bytes), &read(false, None), SHA1));
    assert!(kept(None, &read(false, None), SHA1).unwrap().is_empty());
    // Another checksum first read, or a trailer its payload doesn't hash to.
    changed(kept(Some(&bytes), &read(true, Some(oid(1))), SHA1));
    changed(kept(Some(&bytes), &read(true, None), SHA1));
    let mut torn = bytes.clone();
    torn[13] ^= 1;
    changed(kept(Some(&torn), &read(true, Some(checksum)), SHA1));
    // A present index with no checksum at all is unsupported; one that
    // had a checksum when first read has changed.
    let mut zero = bytes.clone();
    let at = zero.len() - 20;
    zero[at..].fill(0);
    match kept(Some(&zero), &read(true, None), SHA1) {
        Err(Stopped::Unsupported(why)) => assert!(why.contains("without its checksum"), "{why}"),
        other => panic!("{other:?}"),
    }
    changed(kept(Some(&zero), &read(true, Some(checksum)), SHA1));
    // F2: with no checksum, malformed REUC data still refuses.
    let mut zero_bad = sealed(&payload(2, &[named("a")], &[(b"REUC", b"f\0".to_vec())]));
    let at = zero_bad.len() - 20;
    zero_bad[at..].fill(0);
    match kept(Some(&zero_bad), &read(true, None), SHA1) {
        Err(Stopped::Refused(e)) => assert!(e.to_string().contains("left as it was"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_whole_file_check_confirms_only_malformed_bytes() {
    let good = sealed(&payload(2, &[named("a")], &[]));
    assert_eq!(check(&good, SHA1), Ok(()));
    let mut torn = good.clone();
    torn[13] ^= 1;
    assert!(matches!(check(&torn, SHA1), Err(Malformed::Index(why)) if why.contains("checksum")));
    let unknown = sealed(&payload(2, &[named("a")], &[(b"ABCD", vec![])]));
    assert!(matches!(check(&unknown, SHA1), Err(Malformed::Index(_))));
    let bad_reuc = sealed(&payload(2, &[named("a")], &[(b"REUC", b"f\0".to_vec())]));
    assert!(matches!(
        check(&bad_reuc, SHA1),
        Err(Malformed::ResolveUndo(_))
    ));
    // A malformed REUC refuses with its own diagnostic, never a hand-off.
    match Stopped::from(Malformed::ResolveUndo("x".into())) {
        Stopped::Refused(e) => {
            let text = e.to_string();
            assert!(text.contains("left as it was") && !text.contains("git yourself"));
        }
        other => panic!("{other:?}"),
    }
}

/// A version 4 entry: all zeros but its flags (the name's length), the
/// prefix varint `strip` and the name's suffix.
fn entry_v4(len: u16, strip: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 40 + SHA1.len_in_bytes()];
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(strip);
    out.extend_from_slice(suffix);
    out.push(0);
    out
}

/// V4 F2: every truncation point of a valid REUC extension, its size
/// field kept or adjusted to what is left, in a version 2, 3 or 4 index,
/// is the REUC refusal, never an index failure; but a cut leaving a valid
/// extension (a zero-size one, or one ending at a record's end, when the
/// size is adjusted) is a valid index, and reads.
#[test]
fn every_truncation_of_reuc_is_its_refusal_in_every_version() {
    let data = reuc_data(&[
        (b"f", ["100644", "100644", "100644"], &[1, 2, 3]),
        (b"g", ["0", "100755", "0"], &[4]),
    ]);
    let boundaries = {
        let first = decode(&data, SHA1).unwrap()[..1].to_vec();
        [0, encode(&first).len(), data.len()]
    };
    let versions: [(u32, Vec<Vec<u8>>); 3] = [
        (2, vec![named("a"), named("bb")]),
        (3, vec![named("a"), entry(2, b"bb", true)]),
        (
            4,
            vec![entry_v4(1, &[0], b"a"), entry_v4(2, &[0x80, 0], b"bb")],
        ),
    ];
    for (version, entries) in versions {
        let whole = payload(
            version,
            &entries,
            &[(b"TREE", vec![0; 3]), (b"REUC", data.clone())],
        );
        assert_eq!(resolve_undo(&whole, SHA1).unwrap().len(), 2, "v{version}");
        let reuc_at = whole.len() - data.len() - 8;
        for cut in 1..8 + data.len() {
            for adjusted in [false, true] {
                let mut bytes = whole[..reuc_at + cut].to_vec();
                if adjusted {
                    if cut < 8 {
                        continue;
                    }
                    let size = u32::try_from(cut - 8).unwrap().to_be_bytes();
                    bytes[reuc_at + 4..reuc_at + 8].copy_from_slice(&size);
                    if boundaries.contains(&(cut - 8)) {
                        assert!(resolve_undo(&bytes, SHA1).is_ok(), "v{version} {cut}");
                        continue;
                    }
                }
                let got = resolve_undo(&bytes, SHA1);
                assert!(
                    matches!(got, Err(Malformed::ResolveUndo(_))),
                    "v{version} cut {cut} adjusted {adjusted}: {got:?}"
                );
                // With any trailer, the whole-file check refuses it the same.
                for trailer in [[0u8; 20], [7u8; 20]] {
                    let mut file = bytes.clone();
                    file.extend_from_slice(&trailer);
                    assert!(
                        matches!(check(&file, SHA1), Err(Malformed::ResolveUndo(_))),
                        "v{version} cut {cut} adjusted {adjusted}"
                    );
                }
            }
        }
    }
}
