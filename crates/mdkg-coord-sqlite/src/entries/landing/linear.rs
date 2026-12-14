use super::*;

impl Judge<'_> {
    /// What bounds a fast-forward landing of head H, the head of every
    /// round in `rounds` (D1), or why nothing does: B, the base of the
    /// first walk [`walks_to`] lists (deepest first) to one of them whose
    /// first round is anchored on main, H on `at`'s first-parent line, and
    /// the main tip H arrived on, which must hold B. B is then no newer
    /// than the tip main fast-forwarded from, so `rev-list H ^B` holds
    /// everything the fast-forward brought.
    ///
    /// With gate-time starts: where the stored starts alone bound H (the
    /// first walk from a stored main start, its base held by the arrival
    /// tip), that bound is used unchanged. Only where it fails (`Unanchored`,
    /// `StaleAnchor`) do the other candidates bound H, with
    /// [`Starts::AtGate`]: every walk to those rounds whose first round is
    /// anchored on main, stored starts first, then gate-time ones, the first
    /// whose base the arrival tip holds; else a gate-time base the arrival
    /// tip lacks, which arrived in the landing move with its stacked
    /// predecessor and bounds with the arrival tip (`H ^arrival ∪ H ^B`);
    /// else `StaleAnchor`. That search is optional: past the walk bound it
    /// finds nothing.
    pub(super) fn bound(
        &mut self,
        rounds: &[&Round],
        at: &str,
    ) -> Result<Result<Bound, Note>, EntryError> {
        let head = &rounds[0].head;
        // Today's: over the stored rounds, the first round with a walk
        // from a main start, and that walk's base.
        let mut today = None;
        for r in rounds {
            let Some(s) = self.stored.iter().find(|s| s.id == r.id) else {
                continue;
            };
            today = walks_to(self.stored, s)?
                .into_iter()
                .find(|w| w[0].anchored.as_deref() == Some("main"))
                .map(|w| w[0].base.clone());
            if today.is_some() {
                break;
            }
        }
        // The other candidates, searched only where today's code fails H.
        let mut others = None;
        if today.is_none() {
            let found = self.candidates(rounds);
            if found.is_empty() {
                return Ok(Err(Note::Unanchored));
            }
            others = Some(found);
        }
        if head != at && !self.env.on_first_parent_line(head, at)? {
            return Ok(Err(Note::OffLine));
        }
        let Some(arrived) = self.arrival(head)? else {
            return Ok(Err(Note::NoArrival));
        };
        if let Some(base) = today
            && self.env.contains(&base, &arrived)?
        {
            return Ok(Ok(Bound {
                base,
                arrival: None,
                today: true,
            }));
        }
        let others = match others {
            Some(found) => found,
            None => self.candidates(rounds),
        };
        for (base, start, _) in &others {
            if self.env.contains(base, &arrived)? {
                self.use_witness(start);
                return Ok(Ok(Bound {
                    base: base.clone(),
                    arrival: None,
                    today: false,
                }));
            }
        }
        if let Some((base, start, _)) = others.iter().find(|(_, _, promoted)| *promoted) {
            self.use_witness(start);
            return Ok(Ok(Bound {
                base: base.clone(),
                arrival: Some(arrived),
                today: false,
            }));
        }
        Ok(Err(Note::StaleAnchor(arrived)))
    }

    /// The bound's other candidates for the rounds at one head: each walk
    /// to them over the rounds with gate-time starts whose first round is
    /// anchored on main, `(base, first round, promoted)`, stored starts
    /// before gate-time ones. An optional search: a round whose walks pass
    /// the bound adds none.
    fn candidates(&self, rounds: &[&Round]) -> Vec<(String, String, bool)> {
        let (mut stored, mut promoted) = (Vec::new(), Vec::new());
        if self.starts == Starts::Stored {
            return stored;
        }
        for r in rounds {
            let Ok(walks) = walks_to(self.own, r) else {
                continue;
            };
            for w in walks {
                match w[0].anchored.as_deref() {
                    Some("main") => stored.push((w[0].base.clone(), w[0].id.clone(), false)),
                    Some(PROMOTED) => promoted.push((w[0].base.clone(), w[0].id.clone(), true)),
                    _ => {}
                }
            }
        }
        stored.extend(promoted);
        stored
    }

    /// A gate-time start's witness, when own round `start` has one, is
    /// evidence for the gate.
    fn use_witness(&mut self, start: &str) {
        if let Some(w) = self.witnesses.get(start) {
            self.used_rounds
                .insert((w.node_uuid.clone(), w.round.clone()));
        }
    }

    /// D3: fast-forwarded head `head` needs no bound of its own when a
    /// later head among `heads` holds it, that later head is bounded by B,
    /// and the main tip `head` arrived on holds B. What `head`'s
    /// fast-forward brought (`rev-list head ^arrival`) then lies inside
    /// the later head's `rev-list H ^B`, which that head's check
    /// judges, with the commits between them.
    pub(super) fn covered_by_later(
        &mut self,
        head: &str,
        heads: &[(&str, Result<Bound, Note>)],
    ) -> Result<bool, EntryError> {
        let mut arrived: Option<Option<String>> = None;
        for (later, bound) in heads {
            // Only today's bound skips an earlier head: one a gate-time
            // or other start gave never does, so a promotion uncharges
            // nothing the head's own bound charged.
            let Ok(bound) = bound else {
                continue;
            };
            if !bound.today {
                continue;
            }
            if *later == head || !self.env.contains(head, later)? {
                continue;
            }
            if arrived.is_none() {
                arrived = Some(self.arrival(head)?);
            }
            if let Some(Some(tip)) = &arrived
                && self.env.contains(&bound.base, tip)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A fast-forward landing of head H that `bound` bounds (D1): B
    /// stands in for the landing's first parent, so R2's covers judge
    /// `rev-list H ^B`. A later commit on `at`'s first-parent line can't
    /// be told from the lane's own, so each not yet `judged` is judged by
    /// [`Self::after_fast_forward`]. There is no landing merge, so no
    /// resolution (R3) and no recorded landing.
    pub(super) fn fast_forward(
        &mut self,
        head: &str,
        bound: &Bound,
        at: &str,
        judged: &mut BTreeSet<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        match &bound.arrival {
            None => self.residue(&bound.base, head, out)?,
            // Two reads, each with its own lower bound, never one
            // `rev-list H ^arrival ^B`.
            Some(arrival) => self.residue_arms(&[arrival, &bound.base], head, out)?,
        }
        for c in self
            .env
            .range_commits(&bound.base, head, true)?
            .unwrap_or_default()
        {
            if !out.landed.iter().any(|(x, _)| *x == c.0) {
                out.landed.push(c);
            }
        }
        let Some(line) = self.env.range_commits(head, at, true)? else {
            out.uncovered
                .push(Uncovered::unnamed(head, Why::FastForward, Note::Unread));
            return Ok(());
        };
        for (c, parents) in line {
            if judged.insert(c.clone()) {
                self.after_fast_forward(&c, &parents, out)?;
            }
        }
        Ok(())
    }

    /// The main tip `head` arrived on (F1), from the main ref's reflog,
    /// newest first, whose newest move must have left the ref at its tip
    /// now (F8: an unlogged write, or deleted entries, break that): the tip
    /// when it doesn't hold `head` yet (the tip a landing would start
    /// from); otherwise the old id of the move that brought `head` in, the
    /// newest whose old id lacks it. Each move read on the way must start
    /// where the next older one ended, so an expired or deleted entry never
    /// lets an older tip pass for the one `head` arrived on. `None`, which
    /// bounds nothing, when there's no reflog or main tip, the newest move
    /// didn't end at the tip, a move created the ref already holding
    /// `head`, the chain breaks, or the log ends first.
    fn arrival(&mut self, head: &str) -> Result<Option<String>, EntryError> {
        if self.main_log.is_none() {
            self.main_log = Some(self.env.main_reflog()?);
        }
        let moves = self.main_log.clone().flatten().unwrap_or_default();
        let Some((_, tip)) = moves.first() else {
            return Ok(None);
        };
        match self.main_tips().first() {
            Some(now) if now.eq_ignore_ascii_case(tip) => {}
            _ => return Ok(None),
        }
        if !self.env.contains(head, tip)? {
            return Ok(Some(tip.clone()));
        }
        for (i, (old, _)) in moves.iter().enumerate() {
            let Some(old) = old else {
                return Ok(None);
            };
            if !self.env.contains(head, old)? {
                return Ok(Some(old.clone()));
            }
            match moves.get(i + 1) {
                Some((_, older)) if older.eq_ignore_ascii_case(old) => {}
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// D1: a first-parent commit of `at` after a reviewed head a
    /// fast-forward landed is covered only by a landed receipt that holds
    /// it, one of the task's closed rounds, or, for one that isn't a
    /// merge, changing nothing or only graph paths. A merge also has every
    /// commit its side brought judged by R2's covers (D2, 2026-11-24:
    /// the task's rounds, another task's clean round, a clean remerge or a
    /// landed attested fix), as a `--no-ff` landing of the same history
    /// would, and is then covered by the task's rounds or its clean
    /// remerge, judged before any diff (F3: one that kept its first
    /// parent's tree and dropped its side's change differs from its first
    /// parent in nothing). Otherwise it's `fast_forward`, with every path
    /// it changed, a merge's those it differs from any parent in.
    fn after_fast_forward(
        &mut self,
        c: &str,
        parents: &[String],
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.receipt_holds(c)? {
            return Ok(());
        }
        let paths = if parents.len() > 1 {
            for side in &parents[1..] {
                self.residue(&parents[0], side, out)?;
            }
            if self.own_holds(c)? || self.clean_merge(c, parents)? {
                return Ok(());
            }
            let mut paths = BTreeSet::new();
            for p in parents {
                paths.extend(self.env.diff_paths(p, c)?);
            }
            paths
        } else {
            if self.own_holds(c)? {
                return Ok(());
            }
            let paths = self.env.commit_paths(c)?.0;
            if paths.is_empty() || self.graph_only(&paths) {
                return Ok(());
            }
            paths
        };
        out.uncovered.push(Uncovered::with_paths(
            c,
            Why::FastForward,
            paths.into_iter().collect(),
            Note::MergeUnchecked,
        ));
        Ok(())
    }
}
