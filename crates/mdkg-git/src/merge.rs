//! The merge driver for node files: what git runs, as
//! `merge-driver node %O %A %B %L %P`, to merge one node file of a merge.
//!
//! A three-way line merge in this process, with one rule git's own merge
//! doesn't have: when both sides only appended lines after the ancestor's
//! last line (a progress section each, say), the result keeps both
//! appends, ours first, then theirs, each once; lines both appends
//! start with are written once, before the rest of each. Every other change merges
//! as a line merge does: a change only one side made is taken, the same
//! change on both sides is taken once, and two different changes to the
//! same lines, or to lines next to each other, are a conflict with
//! git's markers. Front matter is lines like any other, so two different
//! front-matter changes still conflict.
//!
//! It starts no process and reads no file: [`node`] takes the three
//! versions as bytes.

/// The driver's name in git config (`merge.<name>.driver`) and in the
/// attribute that selects it (`merge=<name>`).
pub const DRIVER: &str = "mdkg-node";

/// What follows the program in the driver's command line: git puts the
/// ancestor's, ours' and theirs' temporary files, the conflict marker size
/// and the file's path in place of `%O %A %B %L %P`.
pub const DRIVER_ARGS: &str = "merge-driver node %O %A %B %L %P";

/// The marker size git uses when it names none.
pub const DEFAULT_MARKER_SIZE: usize = 7;

/// The most cells the line matching of one changed stretch may use; past
/// it the stretch is one change, so the merge stays correct, only coarser.
const MATCH_CELLS: usize = 4_000_000;

/// The driver's command line for `program`, as git config holds it: the
/// program as one shell word, then [`DRIVER_ARGS`].
pub fn driver_command(program: &str) -> String {
    let word = mdkg_format::shell::posix_word(
        program,
        Some("/._-+"),
        mdkg_format::shell::Apostrophe::Backslash,
    );
    format!("{word} {DRIVER_ARGS}")
}

/// A merge's result: the merged bytes, with conflict markers where
/// `conflicts` is more than 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub bytes: Vec<u8>,
    pub conflicts: usize,
}

/// Merges `ours` and `theirs`, two versions of a node file, from their
/// common `ancestor`, as the module says. `marker_size` is the length of
/// each conflict marker (git's `%L`).
pub fn node(ancestor: &[u8], ours: &[u8], theirs: &[u8], marker_size: usize) -> Merged {
    let clean = |bytes: &[u8]| Merged {
        bytes: bytes.to_vec(),
        conflicts: 0,
    };
    if ours == theirs || theirs == ancestor {
        return clean(ours);
    }
    if ours == ancestor {
        return clean(theirs);
    }
    let o = lines(ancestor);
    let a = lines(ours);
    let b = lines(theirs);
    let ha = diff(&o, &a);
    let hb = diff(&o, &b);
    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut conflicts = 0;
    // `pos`: the next ancestor line not yet written; `da` and `db`: how far
    // each side's line numbers run ahead of the ancestor's before `pos`.
    let (mut pos, mut da, mut db) = (0usize, 0isize, 0isize);
    let (mut ia, mut ib) = (0usize, 0usize);
    loop {
        let next = match (ha.get(ia), hb.get(ib)) {
            (None, None) => break,
            (Some(x), None) => x.o.0,
            (None, Some(y)) => y.o.0,
            (Some(x), Some(y)) => x.o.0.min(y.o.0),
        };
        out.extend(o[pos..next].iter().copied().flatten());
        // The region: every hunk of either side that overlaps or touches
        // it, so changes to neighbouring lines meet in one region, as in
        // git's merge.
        let (start, mut end) = (next, next);
        let (first_a, first_b) = (ia, ib);
        loop {
            let mut grew = false;
            while let Some(h) = ha.get(ia).filter(|h| h.o.0 <= end) {
                end = end.max(h.o.1);
                ia += 1;
                grew = true;
            }
            while let Some(h) = hb.get(ib).filter(|h| h.o.0 <= end) {
                end = end.max(h.o.1);
                ib += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        let (a_range, a_shift) = side_range(&ha[first_a..ia], start, end, da);
        let (b_range, b_shift) = side_range(&hb[first_b..ib], start, end, db);
        da += a_shift;
        db += b_shift;
        let at = &a[a_range.0..a_range.1];
        let bt = &b[b_range.0..b_range.1];
        if first_a == ia {
            out.extend(bt.iter().copied().flatten());
        } else if first_b == ib || at == bt {
            out.extend(at.iter().copied().flatten());
        } else if start == end && end == o.len() && !o.is_empty() {
            // Both only appended after the ancestor's end: both appends,
            // ours first, each once.
            if at.starts_with(bt) {
                out.extend(at.iter().copied().flatten());
            } else if bt.starts_with(at) {
                out.extend(bt.iter().copied().flatten());
            } else {
                // Lines both appends start with (a section that reached
                // both sides by different commits, as a squash or rebase
                // merge leaves it) come once: ours whole, then theirs
                // after them. Shared blank lines at the end of that
                // stretch stay with theirs, so a stretch of blank lines
                // only isn't shared and each append keeps the blank line
                // before it.
                let mut shared = at.iter().zip(bt).take_while(|(x, y)| x == y).count();
                while shared > 0 && blank(at[shared - 1]) {
                    shared -= 1;
                }
                out.extend(at.iter().copied().flatten());
                end_line(&mut out);
                out.extend(bt[shared..].iter().copied().flatten());
            }
        } else {
            conflicts += 1;
            let marker = |c: u8| vec![c; marker_size.max(1)];
            out.extend(marker(b'<'));
            out.extend(b" ours\n");
            out.extend(at.iter().copied().flatten());
            end_line(&mut out);
            out.extend(marker(b'='));
            out.push(b'\n');
            out.extend(bt.iter().copied().flatten());
            end_line(&mut out);
            out.extend(marker(b'>'));
            out.extend(b" theirs\n");
        }
        pos = end;
    }
    out.extend(o[pos..].iter().copied().flatten());
    Merged {
        bytes: out,
        conflicts,
    }
}

/// Ends `out` with a line break, unless it's empty or ends with one.
fn end_line(out: &mut Vec<u8>) {
    if out.last().is_some_and(|b| *b != b'\n') {
        out.push(b'\n');
    }
}

/// Whether `line` holds only white space.
fn blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

/// `text` as lines, each with its line break (the last may have none).
fn lines(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|b| *b == b'\n').collect()
}

/// One change from the ancestor to a side: ancestor lines `o.0..o.1`
/// became the side's lines `x.0..x.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hunk {
    o: (usize, usize),
    x: (usize, usize),
}

/// A side's lines for the ancestor region `start..end`, given its hunks
/// in that region and its shift before it; and how much the region
/// shifts its later lines.
fn side_range(hunks: &[Hunk], start: usize, end: usize, shift: isize) -> ((usize, usize), isize) {
    let grown: isize = hunks
        .iter()
        .map(|h| (h.x.1 - h.x.0) as isize - (h.o.1 - h.o.0) as isize)
        .sum();
    let from = (start as isize + shift) as usize;
    let to = (end as isize + shift + grown) as usize;
    ((from, to), grown)
}

/// The changes from `o` to `x`, in order, each a maximal run of lines not
/// matched between them. Matching keeps a longest common subsequence and,
/// among equal ones, matches each line as early as it can, so lines added
/// after an unchanged ending come out appended at the end.
fn diff(o: &[&[u8]], x: &[&[u8]]) -> Vec<Hunk> {
    let prefix = o.iter().zip(x).take_while(|(p, q)| p == q).count();
    let suffix = o[prefix..]
        .iter()
        .rev()
        .zip(x[prefix..].iter().rev())
        .take_while(|(p, q)| p == q)
        .count();
    let (om, xm) = (&o[prefix..o.len() - suffix], &x[prefix..x.len() - suffix]);
    if om.is_empty() && xm.is_empty() {
        return Vec::new();
    }
    let whole = Hunk {
        o: (prefix, prefix + om.len()),
        x: (prefix, prefix + xm.len()),
    };
    if om.is_empty() || xm.is_empty() {
        return vec![whole];
    }
    let (n, m) = (om.len(), xm.len());
    if (n + 1).saturating_mul(m + 1) > MATCH_CELLS {
        return vec![whole];
    }
    // `table[i * (m + 1) + j]`: the longest common subsequence of
    // `om[i..]` and `xm[j..]`.
    let w = m + 1;
    let mut table = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * w + j] = if om[i] == xm[j] {
                table[(i + 1) * w + j + 1] + 1
            } else {
                table[(i + 1) * w + j].max(table[i * w + j + 1])
            };
        }
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut open: Option<(usize, usize)> = None;
    let mut close = |open: &mut Option<(usize, usize)>, i: usize, j: usize| {
        if let Some((oi, xj)) = open.take() {
            hunks.push(Hunk {
                o: (prefix + oi, prefix + i),
                x: (prefix + xj, prefix + j),
            });
        }
    };
    while i < n || j < m {
        if i < n && j < m && om[i] == xm[j] {
            close(&mut open, i, j);
            i += 1;
            j += 1;
            continue;
        }
        open.get_or_insert((i, j));
        if j == m || (i < n && table[(i + 1) * w + j] >= table[i * w + j + 1]) {
            i += 1;
        } else {
            j += 1;
        }
    }
    close(&mut open, i, j);
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "---\nid: task-1\nstatus: todo\n---\n# Overview\n\nThe task.\n";

    fn merge(o: &str, a: &str, b: &str) -> (String, usize) {
        let m = node(o.as_bytes(), a.as_bytes(), b.as_bytes(), 7);
        (String::from_utf8(m.bytes).unwrap(), m.conflicts)
    }

    #[test]
    fn two_appended_sections_merge_with_ours_first() {
        let ours = format!("{BASE}\n# Progress (a)\n\n- one\n");
        let theirs = format!("{BASE}\n# Progress (b)\n\n- two\n");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 0, "{out}");
        assert_eq!(
            out,
            format!("{BASE}\n# Progress (a)\n\n- one\n\n# Progress (b)\n\n- two\n")
        );
        // The other way round, theirs is second.
        let (out, _) = merge(BASE, &theirs, &ours);
        assert!(out.find("(b)").unwrap() < out.find("(a)").unwrap(), "{out}");
    }

    #[test]
    fn an_append_both_sides_made_comes_once() {
        let same = format!("{BASE}\n# Progress\n\n- one\n");
        assert_eq!(merge(BASE, &same, &same), (same.clone(), 0));
        // One side holds the other's append and more: the longer, once.
        let more = format!("{same}- two\n");
        assert_eq!(merge(BASE, &same, &more), (more.clone(), 0));
        assert_eq!(merge(BASE, &more, &same), (more, 0));
    }

    #[test]
    fn a_section_both_appends_start_with_comes_once() {
        // Section b reached both sides by different commits (a squash
        // merge, say); then each side appended its own section after it.
        let b = format!("{BASE}\n# Progress (b)\n\n- shared\n");
        let ours = format!("{b}\n# Progress (c)\n\n- ours\n");
        let theirs = format!("{b}\n# Progress (a)\n\n- theirs\n");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 0, "{out}");
        assert_eq!(
            out,
            format!("{b}\n# Progress (c)\n\n- ours\n\n# Progress (a)\n\n- theirs\n")
        );
        // Appends that share only their opening blank line keep it each.
        let ours = format!("{BASE}\n# One\n");
        let theirs = format!("{BASE}\n# Two\n");
        let (out, _) = merge(BASE, &ours, &theirs);
        assert_eq!(out, format!("{BASE}\n# One\n\n# Two\n"));
    }

    #[test]
    fn a_change_elsewhere_merges_beside_an_append() {
        let ours = BASE.replace("status: todo", "status: done") + "\n# Progress (a)\n";
        let theirs = format!("{BASE}\n# Progress (b)\n");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 0, "{out}");
        assert_eq!(
            out,
            BASE.replace("status: todo", "status: done") + "\n# Progress (a)\n\n# Progress (b)\n"
        );
    }

    #[test]
    fn two_front_matter_changes_conflict() {
        let ours = BASE.replace("status: todo", "status: done");
        let theirs = BASE.replace("status: todo", "status: backlog");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 1, "{out}");
        assert!(
            out.contains("<<<<<<< ours\nstatus: done\n=======\nstatus: backlog\n>>>>>>> theirs\n"),
            "{out}"
        );
    }

    #[test]
    fn an_append_that_also_edits_the_last_line_conflicts() {
        let ours = BASE.replace("The task.", "The task, edited.") + "\n# Progress (a)\n";
        let theirs = format!("{BASE}\n# Progress (b)\n");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 1, "{out}");
        assert!(out.starts_with("---\nid: task-1"), "{out}");
    }

    #[test]
    fn two_edits_of_one_line_conflict_and_one_side_s_edit_is_taken() {
        let ours = BASE.replace("The task.", "Ours.");
        let theirs = BASE.replace("The task.", "Theirs.");
        assert_eq!(merge(BASE, &ours, &theirs).1, 1);
        assert_eq!(merge(BASE, &ours, BASE), (ours.clone(), 0));
        assert_eq!(merge(BASE, BASE, &ours), (ours, 0));
    }

    #[test]
    fn edits_of_neighbouring_lines_conflict_as_in_git() {
        let ours = BASE.replace("id: task-1", "id: task-2");
        let theirs = BASE.replace("status: todo", "status: done");
        assert_eq!(merge(BASE, &ours, &theirs).1, 1);
        // Far apart, they merge.
        let theirs = BASE.replace("The task.", "Theirs.");
        let (out, conflicts) = merge(BASE, &ours, &theirs);
        assert_eq!(conflicts, 0, "{out}");
        assert_eq!(
            out,
            BASE.replace("id: task-1", "id: task-2")
                .replace("The task.", "Theirs.")
        );
    }

    #[test]
    fn two_new_files_never_merge_as_appends() {
        // An add/add merge has an empty ancestor: both whole files are no
        // appends to keep.
        let (out, conflicts) = merge("", "a\n", "b\n");
        assert_eq!(conflicts, 1, "{out}");
    }

    #[test]
    fn an_ancestor_with_no_final_line_break_isn_t_appended_to() {
        let base = "x";
        let (_, conflicts) = merge(base, "x\nours\n", "x\ntheirs\n");
        assert_eq!(conflicts, 1);
    }

    #[test]
    fn a_marker_size_and_a_missing_final_line_break_are_kept() {
        let m = node(b"a\n", b"b", b"c", 9);
        assert_eq!(m.conflicts, 1);
        assert_eq!(
            String::from_utf8(m.bytes).unwrap(),
            "<<<<<<<<< ours\nb\n=========\nc\n>>>>>>>>> theirs\n"
        );
    }

    #[test]
    fn an_append_keeps_its_place_after_a_repeated_last_line() {
        // The ancestor ends with a blank line and each append holds blank
        // lines: still appends at the end.
        let base = "# Overview\n\ntext\n\n";
        let (out, conflicts) = merge(
            base,
            "# Overview\n\ntext\n\na\n\n",
            "# Overview\n\ntext\n\nb\n\n",
        );
        assert_eq!(conflicts, 0, "{out}");
        assert_eq!(out, "# Overview\n\ntext\n\na\n\nb\n\n");
    }

    #[test]
    fn the_command_line_names_one_program_word() {
        assert_eq!(
            driver_command("/usr/local/bin/mdkg"),
            "/usr/local/bin/mdkg merge-driver node %O %A %B %L %P"
        );
        assert_eq!(
            driver_command("/Users/a b/mdkg"),
            "'/Users/a b/mdkg' merge-driver node %O %A %B %L %P"
        );
        assert_eq!(
            driver_command("/tmp/it's/mdkg"),
            r"'/tmp/it'\''s/mdkg' merge-driver node %O %A %B %L %P"
        );
    }
}
