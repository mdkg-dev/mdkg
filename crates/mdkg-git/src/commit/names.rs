//! Named paths spelled one way only (KCOMMITGAPS R3,
//! docs/design/kcommitgaps.md): where the disk may treat two spellings
//! as one file, a named path that another spelling would alias refuses,
//! before anything is read for it.
//!
//! - **What git does.** `core.ignoreCase` makes git fold ASCII case only
//!   (`fspathcmp` is `strcasecmp`, its name hash folds `A-Z`). Git built
//!   for macOS precomposes names (`core.precomposeUnicode`), and APFS and
//!   HFS+ open case and canonical (NFC, NFD) variants of a name as one
//!   file whatever the config says.
//! - **Two predicates.** `git_folds` is the config (a malformed value
//!   refuses, as git refuses one); it decides the requirement's non-ASCII
//!   refusal. An `include` the isolated open doesn't follow leaves it
//!   unknown: a non-ASCII name then refuses too, and the alias checks run.
//!   `disk_may_fold` is `git_folds`, unknown, or an Apple host; it decides
//!   the alias checks.
//! - **The key.** Two spellings alias when their keys match: ASCII case
//!   folded; on Apple, the file system's fold ([`fold`]): the code points
//!   HFS+ ignores dropped, the canonical decomposition (which orders
//!   combining marks, so `q\u{323}\u{301}` and `q\u{301}\u{323}` match),
//!   and full Unicode case folding (`Straße` and `Strasse`, `ſ` and `s`,
//!   `ς` and `σ` match), to a fixed point. The spelling compared is always
//!   the raw bytes.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use super::{Refusal, Stopped, entries, refusal};

/// How the repository's names are compared.
#[derive(Debug, Clone, Copy)]
pub(super) struct Names {
    /// `core.ignoreCase`, as git reads it.
    pub(super) git_folds: bool,
    /// An `include` the isolated open doesn't follow could set
    /// `core.ignoreCase`: unknown, so taken as folding wherever that
    /// refuses more.
    pub(super) folds_unknown: bool,
    /// Whether the disk may alias two spellings: `git_folds`, unknown, or
    /// Apple.
    pub(super) disk_may_fold: bool,
    /// An Apple host: canonical variants alias too.
    pub(super) apple: bool,
}

impl Names {
    /// The repository's rules, read from its own config (opened isolated).
    pub(super) fn of(repo: &gix::Repository) -> Result<Self, Stopped> {
        let config = repo.config_snapshot();
        // The isolated open follows no include, and one could set
        // core.ignoreCase: never taken as off.
        let includes = ["include", "includeIf"].iter().any(|name| {
            config
                .plumbing()
                .sections_by_name(name)
                .is_some_and(|mut found| found.next().is_some())
        });
        let git_folds = match config.try_boolean("core.ignoreCase") {
            Ok(None) => false,
            Ok(Some(folds)) => folds,
            Err(e) => {
                return Err(refusal(Refusal::CaseConfig {
                    why: format!("core.ignoreCase isn't a boolean: {e}"),
                }));
            }
        };
        let apple = cfg!(target_vendor = "apple");
        Ok(Self {
            git_folds,
            folds_unknown: includes,
            disk_may_fold: git_folds || includes || apple,
            apple,
        })
    }

    /// One segment's key.
    fn key(self, segment: &[u8]) -> Vec<u8> {
        if self.apple
            && !segment.is_ascii()
            && let Ok(text) = std::str::from_utf8(segment)
        {
            // A name whose fold doesn't settle keeps its last round here;
            // a named one refuses in `check_name`.
            return fold(text).0.into_bytes();
        }
        segment.to_ascii_lowercase()
    }

    /// A `/`-joined path's key, segment by segment.
    fn path_key(self, path: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(path.len());
        for (i, segment) in path.split(|b| *b == b'/').enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            out.extend(self.key(segment));
        }
        out
    }

    /// The named path itself (`key` its bytes): with `git_folds`, a
    /// non-ASCII segment refuses; on Apple, a segment that isn't UTF-8,
    /// holds a character outside the Basic Multilingual Plane (gix's
    /// precomposition leaves those unchanged, so its equivalence can't be
    /// judged), holds a code point HFS+ ignores, isn't byte-identical to
    /// both its precomposed and its decomposed form, or whose [`fold`]
    /// doesn't settle refuses.
    pub(super) fn check_name(self, rel: &Path, key: &[u8]) -> Result<(), Stopped> {
        for segment in key.split(|b| *b == b'/') {
            if segment.is_ascii() {
                continue;
            }
            if self.folds_unknown {
                return Err(refusal(Refusal::CaseConfig {
                    why: format!(
                        "{}: a name that isn't ASCII, and an include in the repository's \
                         config could set core.ignoreCase",
                        rel.display()
                    ),
                }));
            }
            if self.git_folds {
                return Err(refusal(Refusal::NonAscii {
                    path: rel.to_path_buf(),
                }));
            }
            if self.apple {
                let plain = std::str::from_utf8(segment).is_ok_and(|text| {
                    text.chars().all(|c| c <= '\u{ffff}' && !hfs_ignorable(c))
                        && fold(text).1
                        && gix::utils::str::precompose(text.into()) == text
                        && gix::utils::str::decompose(text.into()) == text
                });
                if !plain {
                    return Err(refusal(Refusal::Precomposition {
                        path: rel.to_path_buf(),
                    }));
                }
            }
        }
        Ok(())
    }

    /// HEAD's trees along the named path: at each level, every entry
    /// whose key matches the segment's but whose spelling differs refuses.
    pub(super) fn check_head(
        self,
        repo: &gix::Repository,
        head_tree: gix::ObjectId,
        rel: &Path,
        key: &[u8],
    ) -> Result<(), Stopped> {
        if !self.disk_may_fold {
            return Ok(());
        }
        let mut at = Some(head_tree);
        let mut above: Vec<u8> = Vec::new();
        for segment in key.split(|b| *b == b'/') {
            let Some(tree) = at.take() else {
                break;
            };
            let want = self.key(segment);
            for entry in entries(repo, tree)? {
                let name = entry.filename.as_slice();
                if name == segment {
                    if entry.mode.is_tree() {
                        at = Some(entry.oid);
                    }
                } else if self.key(name) == want {
                    let mut spelled = above.clone();
                    spelled.extend_from_slice(name);
                    return Err(refusal(Refusal::FoldsOnto {
                        path: rel.to_path_buf(),
                        entry: path_of(&spelled),
                        in_head: true,
                    }));
                }
            }
            above.extend_from_slice(segment);
            above.push(b'/');
        }
        Ok(())
    }

    /// Every spelling the index holds of each named path and each folder
    /// above one, at any stage, files and folders alike: one pass over the
    /// entries. Empty unless `disk_may_fold`.
    pub(super) fn index_spellings<'a>(
        self,
        index: &gix::index::File,
        named: impl IntoIterator<Item = &'a [u8]>,
    ) -> Spellings {
        let mut wanted: HashMap<Vec<u8>, BTreeSet<Vec<u8>>> = HashMap::new();
        if !self.disk_may_fold {
            return Spellings(wanted);
        }
        for key in named {
            let mut end = 0;
            loop {
                let next = key[end..].iter().position(|b| *b == b'/').map(|i| end + i);
                let prefix = &key[..next.unwrap_or(key.len())];
                wanted.entry(self.path_key(prefix)).or_default();
                match next {
                    Some(slash) => end = slash + 1,
                    None => break,
                }
            }
        }
        for entry in index.entries() {
            let path: &[u8] = entry.path(index).as_ref();
            let mut folded = Vec::with_capacity(path.len());
            let mut start = 0;
            for (i, segment) in path.split(|b| *b == b'/').enumerate() {
                if i > 0 {
                    folded.push(b'/');
                }
                folded.extend(self.key(segment));
                let end = start + segment.len();
                if let Some(seen) = wanted.get_mut(&folded) {
                    seen.insert(path[..end].to_vec());
                }
                start = end + 1;
            }
        }
        Spellings(wanted)
    }

    /// The named path's key, and each of its folders', against the
    /// index's spellings: any other spelling refuses.
    pub(super) fn check_index(
        self,
        spellings: &Spellings,
        rel: &Path,
        key: &[u8],
    ) -> Result<(), Stopped> {
        if !self.disk_may_fold {
            return Ok(());
        }
        let mut end = 0;
        loop {
            let next = key[end..].iter().position(|b| *b == b'/').map(|i| end + i);
            let prefix = &key[..next.unwrap_or(key.len())];
            if let Some(other) = spellings
                .0
                .get(&self.path_key(prefix))
                .and_then(|seen| seen.iter().find(|s| s.as_slice() != prefix))
            {
                return Err(refusal(Refusal::FoldsOnto {
                    path: rel.to_path_buf(),
                    entry: path_of(other),
                    in_head: false,
                }));
            }
            match next {
                Some(slash) => end = slash + 1,
                None => return Ok(()),
            }
        }
    }

    /// The disk along the named path (its folders already checked to be
    /// plain): each segment's existing folder is listed, and a sibling
    /// with the segment's key but other bytes refuses. On Apple a segment
    /// `lstat` finds that the listing doesn't hold refuses too (the disk
    /// resolved it to another spelling). A segment truly absent ends the
    /// walk; a listing error refuses.
    pub(super) fn check_disk(self, top: &Path, rel: &Path, key: &[u8]) -> Result<(), Stopped> {
        if !self.disk_may_fold {
            return Ok(());
        }
        let mut folder = top.to_path_buf();
        let mut spelled = PathBuf::new();
        for segment in key.split(|b| *b == b'/') {
            let want = self.key(segment);
            let listing = match std::fs::read_dir(&folder) {
                Ok(listing) => listing,
                Err(e) if crate::status::missing(&e) => return Ok(()),
                Err(e) => return Err(listing_error(&folder, e)),
            };
            let mut exact = false;
            for entry in listing {
                let entry = entry.map_err(|e| listing_error(&folder, e))?;
                let name = entry.file_name();
                let name = name.as_bytes();
                if name == segment {
                    exact = true;
                } else if self.key(name) == want {
                    return Err(refusal(Refusal::SpelledOtherwiseOnDisk {
                        path: rel.to_path_buf(),
                        disk: spelled.join(OsStr::from_bytes(name)),
                    }));
                }
            }
            let here = folder.join(OsStr::from_bytes(segment));
            if !exact {
                // Not listed, yet found by name: the disk resolved it to
                // another spelling the key doesn't match (HFS+ or a
                // Unicode-folding folder on Linux). Refused wherever the disk
                // may fold; an error other than absence refuses too.
                return match std::fs::symlink_metadata(&here) {
                    Err(e) if crate::status::missing(&e) => Ok(()),
                    Err(e) => Err(listing_error(&here, e)),
                    Ok(_) => Err(refusal(Refusal::SpelledOtherwiseOnDisk {
                        path: rel.to_path_buf(),
                        disk: spelled.join(OsStr::from_bytes(segment)),
                    })),
                };
            }
            spelled.push(OsStr::from_bytes(segment));
            folder = here;
        }
        Ok(())
    }
}

/// The index's spellings by key ([`Names::index_spellings`]).
pub(super) struct Spellings(HashMap<Vec<u8>, BTreeSet<Vec<u8>>>);

/// The most rounds [`fold`] takes to settle a name. Every Unicode scalar
/// value settles in fewer (`every_character_s_fold_settles`).
const FOLD_ROUNDS: usize = 4;

/// One round of full case folding, as APFS compares names (Unicode
/// CaseFolding.txt, statuses C and F), from std's full case mappings with
/// no data copied: each character's full uppercase mapping (SpecialCasing
/// included: `ß` → `SS`, `ﬁ` → `FI`), then each of those characters' full
/// lowercase mapping, character by character (no final-sigma context, so
/// `ς` and `σ` both → `σ`), then the canonical decomposition. A round
/// folds at least as much as CaseFolding.txt C+F; where it folds more
/// (Turkish dotless `ı` → `i`, which only the T status maps), two names
/// alias that may not, which only refuses more.
fn fold_round(text: &str) -> String {
    let folded: String = text
        .chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect();
    gix::utils::str::decompose(folded.into()).into_owned()
}

/// A name as the file system compares it on Apple: the code points HFS+
/// ignores dropped, canonically decomposed, then folded ([`fold_round`])
/// until a round changes nothing (`ẞ` → `ß` → `ss` takes two). With
/// whether it settled within [`FOLD_ROUNDS`]: a named segment that
/// doesn't refuses (fail closed); another keeps its last round.
fn fold(text: &str) -> (String, bool) {
    let kept: String = text.chars().filter(|c| !hfs_ignorable(*c)).collect();
    let mut at = gix::utils::str::decompose(kept.into()).into_owned();
    for _ in 0..FOLD_ROUNDS {
        let next = fold_round(&at);
        if next == at {
            return (at, true);
        }
        at = next;
    }
    (at, false)
}

/// A code point HFS+ ignores when it compares names (git's
/// `is_hfs_dotgit`, git commit 6162a1d; Apple TN1150, String Comparison
/// Algorithm). gix-validate keeps the same list private.
fn hfs_ignorable(c: char) -> bool {
    matches!(
        c as u32,
        0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff
    )
}

fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

fn listing_error(folder: &Path, e: io::Error) -> Stopped {
    Stopped::Refused(crate::failure(format!(
        "{} can't be listed: {e}",
        folder.display()
    )))
}

#[cfg(test)]
mod tests {
    #[cfg(target_vendor = "apple")]
    use crate::commit::{Named, Op, Refusal, Request, Stopped, commit_at, expected_head};
    #[cfg(target_vendor = "apple")]
    use std::path::{Path, PathBuf};
    #[cfg(target_vendor = "apple")]
    use std::process::Command;

    #[cfg(target_vendor = "apple")]
    struct Scratch(PathBuf);

    #[cfg(target_vendor = "apple")]
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[cfg(target_vendor = "apple")]
    fn git(dir: &Path, args: &[&str], input: Option<&str>) -> String {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A repository on `main` with one commit, core.ignoreCase and
    /// core.precomposeUnicode off (git writes names byte for byte).
    #[cfg(target_vendor = "apple")]
    fn repo(name: &str) -> (Scratch, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("mdkg-git-names-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let scratch = Scratch(dir.clone());
        crate::test_git::init(&dir, "main");
        git(&dir, &["config", "core.ignoreCase", "false"], None);
        git(&dir, &["config", "core.precomposeUnicode", "false"], None);
        std::fs::write(dir.join("start.md"), "start\n").unwrap();
        git(&dir, &["add", "start.md"], None);
        git(&dir, &["commit", "-q", "-m", "start"], None);
        (scratch, dir)
    }

    /// `path` staged in the index only, holding `text`.
    #[cfg(target_vendor = "apple")]
    fn stage_only(dir: &Path, path: &str, text: &str) {
        let blob = git(dir, &["hash-object", "-w", "--stdin"], Some(text));
        let info = format!("100644,{blob},{path}");
        git(dir, &["update-index", "--add", "--cacheinfo", &info], None);
    }

    #[cfg(target_vendor = "apple")]
    fn commit_one(dir: &Path, name: &str) -> Result<crate::commit::Committed, Stopped> {
        let expected = expected_head(dir)?;
        let named = [Named {
            path: name.into(),
            op: Op::Write,
        }];
        let ident = crate::plumbing::Ident {
            name: "T".into(),
            email: "t@example.invalid".into(),
            offset_minutes: 0,
            reflog_seconds: None,
        };
        let request = Request {
            expected: &expected,
            named: &named,
            message: "m\n",
            ident: &ident,
            max_bytes: u64::MAX,
            require_changed_tree: false,
        };
        commit_at(dir, &request, &mut |_| Ok(()), &mut |_| Ok(()))
    }

    #[cfg(target_vendor = "apple")]
    fn refusal_of(result: Result<crate::commit::Committed, Stopped>) -> Refusal {
        match result {
            Err(Stopped::Refused(e)) => e
                .get_ref()
                .and_then(|e| e.downcast_ref::<Refusal>())
                .cloned()
                .unwrap_or_else(|| panic!("an untyped refusal: {e}")),
            other => panic!("not refused: {other:?}"),
        }
    }

    /// KCOMMITGAPS F3 (review 1), on Apple: HFS+ ignores the zero-width
    /// joiner when it compares names, so `READ\u{200d}ME.md` in HEAD or in
    /// the index aliases `README.md` there; and a name holding one has two
    /// spellings itself.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn hfs_ignorable_code_points_alias_on_apple() {
        let joined = "READ\u{200d}ME.md";
        // HEAD only.
        let (_s, dir) = repo("hfs-head");
        stage_only(&dir, joined, "joined\n");
        git(&dir, &["commit", "-q", "-m", "joined"], None);
        git(&dir, &["update-index", "--force-remove", joined], None);
        std::fs::write(dir.join("README.md"), "plain\n").unwrap();
        assert_eq!(
            refusal_of(commit_one(&dir, "README.md")),
            Refusal::FoldsOnto {
                path: "README.md".into(),
                entry: joined.into(),
                in_head: true,
            }
        );
        // The index only.
        let (_s, dir) = repo("hfs-index");
        stage_only(&dir, joined, "joined\n");
        std::fs::write(dir.join("README.md"), "plain\n").unwrap();
        assert_eq!(
            refusal_of(commit_one(&dir, "README.md")),
            Refusal::FoldsOnto {
                path: "README.md".into(),
                entry: joined.into(),
                in_head: false,
            }
        );
        // The name itself.
        let (_s, dir) = repo("hfs-name");
        std::fs::write(dir.join(joined), "joined\n").unwrap();
        assert_eq!(
            refusal_of(commit_one(&dir, joined)),
            Refusal::Precomposition {
                path: joined.into()
            }
        );
    }

    /// The fold settles for every Unicode scalar value within
    /// `FOLD_ROUNDS`, so no name that has one character refuses for that.
    #[test]
    fn every_character_s_fold_settles() {
        for c in (0..=0x10ffff_u32).filter_map(char::from_u32) {
            assert!(super::fold(&c.to_string()).1, "U+{:04X}", c as u32);
        }
    }

    /// The fold is full case folding, not a lowercase: each pair is one
    /// name to the file system (F5, review 2).
    #[test]
    fn the_fold_is_full_case_folding() {
        for (a, b) in [
            ("Stra\u{df}e", "Strasse"),
            ("\u{1e9e}", "ss"),
            ("\u{17f}tart", "start"),
            ("\u{3c2}", "\u{3c3}"),
            ("\u{fb01}le", "file"),
            ("\u{212a}", "k"),
            ("\u{b5}", "\u{3bc}"),
            ("\u{1fb3}", "\u{3b1}\u{3b9}"),
            ("\u{3d0}", "\u{3b2}"),
            ("\u{345}", "\u{3b9}"),
        ] {
            assert_eq!(super::fold(a).0, super::fold(b).0, "{a:?} {b:?}");
        }
        assert_ne!(super::fold("a").0, super::fold("b").0);
    }

    /// F5 (review 2), on Apple with core.ignoreCase off: a name the file
    /// system's case fold takes for one in HEAD or the index refuses, not
    /// only one a lowercase would: `Strasse.md` beside `Straße.md`, `start.md`
    /// beside `ſtart.md`, `σ.md` beside `ς.md`.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn the_file_system_s_case_fold_aliases_on_apple() {
        for (tracked, named) in [
            ("Stra\u{df}e.md", "Strasse.md"),
            ("\u{17f}tart.md", "start.md"),
            ("\u{3c2}.md", "\u{3c3}.md"),
        ] {
            for in_head in [true, false] {
                let (_s, dir) = repo(&format!("fold-{}-{in_head}", named.len()));
                stage_only(&dir, tracked, "tracked\n");
                if in_head {
                    git(&dir, &["commit", "-q", "-m", "tracked"], None);
                    git(&dir, &["update-index", "--force-remove", tracked], None);
                }
                std::fs::write(dir.join(named), "named\n").unwrap();
                assert_eq!(
                    refusal_of(commit_one(&dir, named)),
                    Refusal::FoldsOnto {
                        path: named.into(),
                        entry: tracked.into(),
                        in_head,
                    },
                    "{tracked:?} {named:?}"
                );
            }
        }
    }
}
