use super::*;

impl Judge<'_> {
    /// The landing that brought `head` into `at` (R1): the merge
    /// [`Env::entry_merge`] finds on `at`'s first-parent line, followed
    /// into the merged side while that side is a landed wave receipt's
    /// head (main took the wave through a wrapper merge). `None` when
    /// `head` is on `at`'s first-parent line itself: a cover only.
    pub(super) fn landing_of(&mut self, head: &str, at: &str) -> Result<Option<Found>, EntryError> {
        let Some((entry, first, side)) = self.env.entry_merge(head, at)? else {
            return Ok(None);
        };
        let mut landing = Landing {
            merge: entry.clone(),
            first: first.clone(),
            side,
        };
        let mut receipts = Vec::new();
        let mut chain = vec![landing.clone()];
        for _ in 0..DEPTH {
            self.landed_receipts()?;
            let Some(receipt) = self
                .receipts
                .iter()
                .flatten()
                .find(|r| r.head.eq_ignore_ascii_case(&landing.side))
            else {
                break;
            };
            match self.env.entry_merge(head, &landing.side)? {
                Some((merge, first, side)) => {
                    landing = Landing { merge, first, side };
                    chain.push(landing.clone());
                    receipts.push(receipt.seq);
                }
                None => break,
            }
        }
        Ok(Some(Found {
            landing,
            chain,
            entry,
            entry_first: first,
            receipts,
        }))
    }

    /// R2: each commit the landing's side brought that its first parent
    /// lacks (`rev-list H ^M1`), covered only by one of the task's closed
    /// rounds, another node's clean closed round, a merge that is a clean
    /// remerge, or a landed attested fix of the task. A commit that isn't
    /// a merge and changed nothing brings nothing; a merge is judged by
    /// its remerge, never by its first-parent diff (an `-s ours` merge
    /// changed nothing against its first parent).
    pub(super) fn residue(
        &mut self,
        first: &str,
        side: &str,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        self.residue_arms(&[first], side, out)
    }

    /// [`Self::residue`] over the union of `side ^first` for each of
    /// `firsts` (as `H ^arrival ∪ H ^B` above): one range read per arm,
    /// each commit judged once, under the first arm that lists it and
    /// with that arm's lower bound for the other nodes' covers.
    pub(super) fn residue_arms(
        &mut self,
        firsts: &[&str],
        side: &str,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        let mut seen = BTreeSet::new();
        for first in firsts {
            let Some(brought) = self.env.range_commits(first, side, false)? else {
                out.uncovered
                    .push(Uncovered::unnamed(side, Why::Residue, Note::Unread));
                return Ok(());
            };
            for (c, parents) in brought {
                if seen.insert(c.clone()) {
                    self.residue_commit(first, c, parents, out)?;
                }
            }
        }
        Ok(())
    }

    /// One commit `c` (with `parents`) a landing's side brought that
    /// `first` lacks, judged by R2's covers ([`Self::residue`]).
    pub(super) fn residue_commit(
        &mut self,
        first: &str,
        c: String,
        parents: Vec<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.own_holds(&c)? || self.attested.contains(&c) || self.others_hold(&c, Some(first))? {
            return Ok(());
        }
        let paths: BTreeSet<String> = if parents.len() > 1 {
            if self.clean_merge(&c, &parents)? {
                return Ok(());
            }
            let mut paths = BTreeSet::new();
            for p in &parents {
                paths.extend(self.env.diff_paths(p, &c)?);
            }
            paths
        } else {
            let paths = self.env.commit_paths(&c)?.0;
            if paths.is_empty() {
                return Ok(());
            }
            paths
        };
        // An octopus whose tree matches its parents names none (F5).
        out.uncovered.push(Uncovered::with_paths(
            &c,
            Why::Residue,
            paths.into_iter().collect(),
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// The lane's own commits a landing brought, with their parents: those
    /// on its merged side's first-parent line that its first parent lacks,
    /// which re-verify reads (R6).
    pub(super) fn own_line(&self, l: &Landing) -> Result<Vec<(String, Vec<String>)>, EntryError> {
        Ok(self
            .env
            .range_commits(&l.first, &l.side, true)?
            .unwrap_or_default())
    }

    /// F9: the parents of merge `l` that it wasn't followed through,
    /// past its first, each with its residue judged against `l`'s first
    /// parent (R2), so a merge with more than two parents covers none of
    /// its sides by landing another. Returns all of `l`'s parents, or
    /// `None` with `l` uncovered when they can't be read.
    pub(super) fn other_sides(
        &mut self,
        l: &Landing,
        out: &mut LandingResidue,
    ) -> Result<Option<Vec<String>>, EntryError> {
        let parents = self
            .env
            .range_commits(&l.first, &l.merge, true)?
            .and_then(|line| {
                line.into_iter()
                    .find(|(c, _)| c.eq_ignore_ascii_case(&l.merge))
            })
            .map(|(_, parents)| parents);
        let Some(parents) = parents.filter(|p| p.len() > 1) else {
            out.uncovered
                .push(Uncovered::unnamed(&l.merge, Why::Residue, Note::Unread));
            return Ok(None);
        };
        for side in &parents[1..] {
            if !side.eq_ignore_ascii_case(&l.side) {
                self.residue(&l.first, side, out)?;
            }
        }
        Ok(Some(parents))
    }

    /// R3: the landing merge, with `parents`, is a clean remerge, or a
    /// receipt holds it. A merge with more than two parents has no
    /// remerge: it's clean only when it differs from none of them (F9).
    /// Its paths are those it resolved differently from both parents, or,
    /// when it kept its first parent whole (`-s ours`), those it differs
    /// from the side in, or, when it kept the side whole, those it differs
    /// from the first parent in; with more parents, those it differs from
    /// any of them in.
    pub(super) fn resolution(
        &mut self,
        l: &Landing,
        parents: &[String],
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.receipt_holds(&l.merge)? {
            return Ok(());
        }
        if parents.len() > 2 {
            let mut paths = BTreeSet::new();
            for p in parents {
                paths.extend(self.env.diff_paths(p, &l.merge)?);
            }
            if !paths.is_empty() {
                out.uncovered.push(Uncovered::with_paths(
                    &l.merge,
                    Why::Resolution,
                    paths.into_iter().collect(),
                    Note::MergeUnchecked,
                ));
            }
            return Ok(());
        }
        if self.clean_merge(&l.merge, parents)? {
            return Ok(());
        }
        let ours = self.env.diff_paths(&l.first, &l.merge)?;
        let theirs = self.env.diff_paths(&l.side, &l.merge)?;
        let mut paths: Vec<String> = ours.intersection(&theirs).cloned().collect();
        if paths.is_empty() {
            paths = theirs.into_iter().collect();
        }
        if paths.is_empty() {
            paths = ours.into_iter().collect();
        }
        out.uncovered.push(Uncovered::with_paths(
            &l.merge,
            Why::Resolution,
            paths,
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// R4: a commit on `at`'s first-parent line after a landing that
    /// touched a landed path is covered only when a landed receipt holds
    /// it ([`crate::wave_receipt::Receipt::holds`]), every path it changed
    /// is under the graph root, or it is a merge that is a clean remerge.
    /// Otherwise it's `main_unattributed`, with the landed paths it
    /// touched. A fast-forward landing's later commits are judged by
    /// [`Self::after_fast_forward`] instead.
    pub(super) fn main_commit(
        &mut self,
        c: &str,
        parents: &[String],
        landed: &BTreeSet<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        let paths = self.env.commit_paths(c)?.0;
        let touched: Vec<String> = paths.intersection(landed).cloned().collect();
        if touched.is_empty()
            || self.graph_only(&paths)
            || self.receipt_holds(c)?
            || (parents.len() > 1 && self.clean_merge(c, parents)?)
        {
            return Ok(());
        }
        out.uncovered.push(Uncovered::with_paths(
            c,
            Why::MainUnattributed,
            touched,
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// Every path is under the graph store's folder.
    pub(super) fn graph_only(&self, paths: &BTreeSet<String>) -> bool {
        match self.env.graph_root() {
            Some(root) => !paths.is_empty() && paths.iter().all(|p| p.starts_with(&root)),
            None => false,
        }
    }

    /// A two-parent merge whose every path that differs from either
    /// parent is a clean remerge ([`Env::clean_remerge`]).
    pub(super) fn clean_merge(&self, c: &str, parents: &[String]) -> Result<bool, EntryError> {
        let [first, side] = parents else {
            return Ok(false);
        };
        let mut paths = self.env.diff_paths(first, c)?;
        paths.extend(self.env.diff_paths(side, c)?);
        if paths.is_empty() {
            return Ok(true);
        }
        let paths: Vec<String> = paths.into_iter().collect();
        self.env.clean_remerge(c, &paths)
    }

    /// One of the task's closed rounds holds `c`: in its head's history,
    /// not in its base's.
    pub(super) fn own_holds(&mut self, c: &str) -> Result<bool, EntryError> {
        for r in self.own {
            if self.env.contains(c, &r.head)? && !self.env.contains(c, &r.base)? {
                self.used_rounds
                    .insert((self.node_uuid.into(), r.id.clone()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Another node's clean closed round holds `c`, found by the rounds'
    /// ranges alone. With `first`, a round whose head `first` already
    /// holds is skipped: it can't hold a commit `first` lacks.
    fn others_hold(&mut self, c: &str, first: Option<&str>) -> Result<bool, EntryError> {
        if self.others.is_none() {
            self.others = Some(other_clean_rounds(self.ledger, self.node_uuid, self.env)?);
        }
        for r in self.others.iter().flatten() {
            if let Some(first) = first
                && self.env.contains(&r.head, first)?
            {
                continue;
            }
            if self.env.contains(c, &r.head)? && !self.env.contains(c, &r.base)? {
                self.used_rounds.insert((r.uuid.clone(), r.id.clone()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A recorded wave receipt whose head a main tip holds (the wave
    /// landed) holds `c` ([`crate::wave_receipt::Receipt::holds`]: on its
    /// head's first-parent line after its base, or listed), whatever `c`'s
    /// message says. R3 and R4 only: a receipt covers no residue (R2).
    pub(super) fn receipt_holds(&mut self, c: &str) -> Result<bool, EntryError> {
        self.landed_receipts()?;
        for r in self.receipts.iter().flatten() {
            if r.holds(c, self.env)? {
                self.used_receipts.insert(r.seq);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The recorded wave receipts whose head a main tip holds, read once.
    fn landed_receipts(&mut self) -> Result<(), EntryError> {
        if self.receipts.is_some() {
            return Ok(());
        }
        let tips = self.main_tips();
        let mut landed = Vec::new();
        for r in crate::wave_receipt::all_receipts(self.ledger)? {
            for tip in &tips {
                if self.env.contains(&r.head, tip)? {
                    landed.push(r);
                    break;
                }
            }
        }
        self.receipts = Some(landed);
        Ok(())
    }

    /// The main ref's tips, read once; none when it can't be read, which
    /// lands no wave.
    pub(super) fn main_tips(&mut self) -> Vec<String> {
        self.main_tips
            .get_or_insert_with(|| self.env.main_tips().ok().flatten().unwrap_or_default())
            .clone()
    }
}
