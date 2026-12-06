//! Selection, ordering and byte limits shared by session-context views.

use std::collections::HashSet;

use super::*;

/// A title as one line of the block: no line breaks or control
/// characters, no `@` (preventing harness `@import` directives), and no
/// comment marker that could close the block.
pub(super) fn one_line(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace('@', "&#64;")
        .replace("<!--", "<\\!--")
        .replace("-->", "--\\>")
}

fn lifetime(pin: &Pin) -> String {
    match &pin.until {
        Some(until) if !pin.permanent => format!("until {until}"),
        _ => "permanent".to_owned(),
    }
}

/// The text of `pins` (judged), with those in force and `shown` drawn.
fn text(session: &Session, pins: &[Judged], shown: &[bool]) -> String {
    let cmd = session.command();
    let mut out = format!(
        "## Session context\n\nThe rulings and working practices in force, one line each: since · \
         node id · until or permanent · title. Pinned with `{cmd} context pin`; live read: \
         `{cmd} context show`; a line's node: `{cmd} show <node id>`.\n"
    );
    let drawn: Vec<&Judged> = pins
        .iter()
        .zip(shown)
        .filter(|(j, s)| **s && j.state == State::InForce)
        .map(|(j, _)| j)
        .collect();
    let stale: Vec<_> = pins
        .iter()
        .zip(shown)
        .filter(|(j, s)| **s && j.state == State::Stale)
        .map(|(j, _)| j)
        .collect();
    for (priority, rulings, practices, stale_heading) in [
        (
            Priority::Safety,
            "Safety rulings",
            "Safety working practices",
            "Stale safety pins",
        ),
        (
            Priority::Normal,
            "Rulings",
            "Working practices",
            "Stale pins",
        ),
    ] {
        for (heading, key) in [(rulings, "rulings"), (practices, "working_practices")] {
            let mut lines = drawn
                .iter()
                .filter(|j| j.heading == key && j.pin.priority == priority)
                .peekable();
            if lines.peek().is_some() {
                out.push_str(&format!("\n### {heading}\n\n"));
            }
            for j in lines {
                out.push_str(&format!(
                    "- {} · {} · {} · {}\n",
                    j.pin.since,
                    j.pin.id,
                    lifetime(&j.pin),
                    one_line(j.title.as_deref().unwrap_or_default())
                ));
            }
        }
        let mut lines = stale
            .iter()
            .filter(|j| j.pin.priority == priority)
            .peekable();
        if lines.peek().is_some() {
            out.push_str(&format!(
                "\n### {stale_heading}\n\nNot in force; `{cmd} doctor` fails until each is unpinned.\n\n"
            ));
        }
        for j in lines {
            out.push_str(&format!(
                "- {} · {} · {}: `{cmd} context unpin {}`\n",
                j.pin.since,
                j.pin.id,
                j.stale.as_deref().unwrap_or_default(),
                j.pin.id
            ));
        }
    }
    if drawn.is_empty() && stale.is_empty() {
        out.push_str("\nNo pins are in force.\n");
    }
    out
}

/// The line that says `left` lines were left out of a render.
fn left_out(session: &Session, left: usize) -> String {
    if left == 0 {
        return String::new();
    }
    format!(
        "\n{left} line(s) left out to stay within {} bytes; `{} context show --json` lists every \
         pin.\n",
        session.max_bytes(),
        session.command()
    )
}

/// Command hint rendered in `AGENTS.md` when non-global pins are in force.
/// Never emits a path link that is dead in ref mode and never emits `@import`.
pub(super) fn scoped_hint(session: &Session) -> String {
    let cmd = session.command();
    format!("\nScoped context: `{cmd} context show --scope task:<id>` or `{cmd} pack <id>`.\n")
}

/// The session's render on `today`: each pin judged, and global lines
/// (`Safety` first, then `Normal`, preserving pinned order within each)
/// drawn while the block stays within `max_bytes`, reserving room for the
/// `left_out` line and the scoped-context command hint. An expired pin
/// isn't drawn, stale or not.
pub(super) fn render(index: &Index, session: &Session, today: i64) -> Render {
    let has_scoped = session
        .pins
        .iter()
        .any(|p| in_force(p, today) && p.scopes.iter().any(|s| s != "global"));
    let footer = if has_scoped {
        scoped_hint(session)
    } else {
        String::new()
    };
    let mut rendered = render_selected(index, session, today, &global(), Some(&footer));
    // The report and doctor account for every configured pin, including
    // pins whose text belongs only in a scope document.
    rendered.pins.extend(
        session
            .pins
            .iter()
            .filter(|p| !p.scopes.iter().any(|s| s == "global"))
            .map(|p| judge(index, p, today)),
    );
    rendered
}

pub(super) fn judge(index: &Index, pin: &Pin, today: i64) -> Judged {
    let found = node(index, &pin.id);
    let why = stale(index, &pin.id);
    Judged {
        pin: pin.clone(),
        state: if !in_force(pin, today) {
            State::Expired
        } else if why.is_some() {
            State::Stale
        } else {
            State::InForce
        },
        heading: if pin.by.starts_with("human:") {
            "rulings"
        } else {
            "working_practices"
        }
        .to_owned(),
        title: found.map(|n| n.title.clone()),
        stale: why.map(str::to_owned),
    }
}

pub(super) fn render_selected(
    index: &Index,
    session: &Session,
    today: i64,
    scopes: &[String],
    bounded_footer: Option<&str>,
) -> Render {
    let mut seen_ids = HashSet::new();
    let mut pins: Vec<Judged> = session
        .pins
        .iter()
        .filter(|p| p.scopes.iter().any(|s| scopes.contains(s)) && seen_ids.insert(p.id.as_str()))
        .map(|p| judge(index, p, today))
        .collect();
    let max = session.max_bytes();
    let drawn = |j: &Judged| matches!(j.state, State::InForce | State::Stale);
    let mut shown: Vec<bool> = pins.iter().map(drawn).collect();
    let footer = bounded_footer.unwrap_or_default();
    let fits = |text: &str, left: usize| {
        (text.len() + left_out(session, left).len() + footer.len()) as u64 <= max
    };
    if bounded_footer.is_some() && !fits(&text(session, &pins, &shown), 0) {
        // Reserve room for the left-out line and the command hint first;
        // admit Safety pins before Normal pins, never splitting a line or
        // underflowing even if 0 pins fit.
        let room = pins.len();
        shown = vec![false; pins.len()];
        let mut order: Vec<_> = (0..pins.len()).collect();
        order.sort_by_key(|&i| pins[i].pin.priority != Priority::Safety);
        for i in order {
            if !drawn(&pins[i]) {
                continue;
            }
            shown[i] = true;
            if !fits(&text(session, &pins, &shown), room) {
                shown[i] = false;
            }
        }
        for (j, s) in pins.iter_mut().zip(&shown) {
            if !s && j.state == State::InForce {
                j.state = State::LeftOut;
            }
        }
    }
    let dropped: Vec<String> = pins
        .iter()
        .zip(&shown)
        .filter(|(j, s)| !**s && matches!(j.state, State::Stale | State::LeftOut))
        .map(|(j, _)| j.pin.id.clone())
        .collect();
    let mut out = text(session, &pins, &shown);
    out.push_str(&left_out(session, dropped.len()));
    out.push_str(footer);
    Render {
        size_warning: None,
        agents_md_max_bytes: session.agents_md_max_bytes(),
        warn_bytes: session.effective_warn_bytes(),
        text: out,
        pins,
        max_bytes: max,
        left_out: dropped,
    }
}

/// The render of a committed graph on the day of `now_ms`: `None` when
/// its config has no `context.session`.
pub(super) fn render_of(snapshot: &Snapshot, now_ms: u64) -> Result<Option<Render>, GraphError> {
    let Some(session) = session(&snapshot.config)? else {
        return Ok(None);
    };
    Ok(Some(render(&snapshot.index, &session, today(now_ms))))
}

/// A render's warnings: each stale pin, pins left out, and any whole-file
/// `AGENTS.md` size warning.
pub(super) fn warnings(render: &Render) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = render
        .pins
        .iter()
        .filter(|j| j.stale.is_some() && j.state != State::Expired)
        .map(|j| {
            Diagnostic::warning(
                Code::ContextStalePin,
                format!(
                    "the pin of {} is stale: its node is {}",
                    j.pin.id,
                    j.stale.as_deref().unwrap_or_default()
                ),
            )
            .with_hint(format!("`{BIN} context unpin {}` removes it", j.pin.id))
        })
        .collect();
    if !render.left_out.is_empty() {
        out.push(
            Diagnostic::warning(
                Code::ContextLeftOut,
                format!(
                    "{} pin(s) left out to stay within {} bytes: {}",
                    render.left_out.len(),
                    render.max_bytes,
                    render.left_out.join(", ")
                ),
            )
            .with_hint("unpin something, or raise context.session.max_bytes"),
        );
    }
    out.extend(render.size_warning.clone());
    out
}

/// Attach a structured warning when the final encoded `AGENTS.md` (including
/// CRLF and user-authored prose outside markers) exceeds `warn_bytes` or
/// `agents_md_max_bytes`.
pub(super) fn warn_total(render: &mut Render, bytes: usize) {
    if bytes as u64 > render.agents_md_max_bytes {
        render.size_warning = Some(
            Diagnostic::warning(
                Code::ContextOverLimit,
                format!(
                    "{AGENTS_MD} is {bytes} bytes, exceeding agents_md_max_bytes ({})",
                    render.agents_md_max_bytes
                ),
            )
            .at(AGENTS_MD, None)
            .with_hint(
                "trim user prose, unpin or scope pins, or raise \
                 context.session.agents_md_max_bytes",
            ),
        );
    } else if bytes as u64 > render.warn_bytes {
        render.size_warning = Some(
            Diagnostic::warning(
                Code::ContextNearLimit,
                format!(
                    "{AGENTS_MD} is {bytes} bytes, exceeding warn_bytes ({})",
                    render.warn_bytes
                ),
            )
            .at(AGENTS_MD, None)
            .with_hint(format!(
                "scope non-global pins (`{BIN} context pin --scope ...`) or trim {AGENTS_MD}"
            )),
        );
    }
}

/// `context render`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderRequest {
    /// Compare only: fail when AGENTS.md's block or any generated
    /// `.mdkg/context/*.md` differs, and write nothing (strictly in-process).
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub check: bool,
}

/// AGENTS.md's session-context block, rendered.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenderData {
    /// Whether the config has `context.session`; without it nothing is
    /// rendered and AGENTS.md is left alone.
    pub configured: bool,
    /// The render, exactly as the block now holds it (or, with `check`,
    /// would hold it); empty when unconfigured.
    pub text: String,
    /// Every configured pin, in order, as judged today: an expired one is
    /// `expired`, and isn't rendered.
    pub pins: Vec<Judged>,
    /// AGENTS.md's block (`updated`, `unchanged`, or `skipped` in a graph
    /// checkout); null when unconfigured.
    pub agents_md: Option<AgentsMd>,
}

/// The text before AGENTS.md's start marker and after its end marker:
/// `Ok(None)` with no block, `Err` for a broken or doubled one.
fn outside(text: &str) -> Result<Option<(&str, &str)>, ()> {
    Ok(block_span(text, BLOCK_START, BLOCK_END)?.map(|(s, _)| {
        let e = text
            .find(BLOCK_END)
            .map_or(text.len(), |e| e + BLOCK_END.len());
        (&text[..s], &text[e..])
    }))
}

/// AGENTS.md's text with the block between its markers holding `inner`,
/// preserving every byte outside the markers and the file's line endings.
pub(super) fn agents_block(
    old: Option<&str>,
    inner: &str,
    require_markers: bool,
) -> Result<String, GraphError> {
    let old = old.unwrap_or_default();
    let Some(before) = outside(old).map_err(|()| bad_block(AGENTS_MD))? else {
        if !require_markers {
            return with_block(Some(old), inner).map_err(|()| bad_block(AGENTS_MD));
        }
        return Err(GraphError::conflict(
            Code::ContextNoBlock,
            format!("{AGENTS_MD} has no mdkg:context block; nothing was written"),
        )
        .with_hint(format!(
            "put `{BLOCK_START}` and `{BLOCK_END}`, each on its own line, where the session \
             context goes, then render again"
        )));
    };
    let new = with_block(Some(old), inner).map_err(|()| bad_block(AGENTS_MD))?;
    if outside(&new).ok().flatten() != Some(before) {
        return Err(GraphError::conflict(
            Code::ContextBadBlock,
            format!(
                "rewriting {AGENTS_MD}'s mdkg:context block would change text outside its \
                 markers; nothing was written"
            ),
        )
        .with_hint("end the end marker's line with a line break, and keep other text off it"));
    }
    Ok(new)
}

/// What `context render` would write, every refusal decided.
pub(super) struct Planned {
    /// The render; `None` when the config has no `context.session`.
    pub(super) render: Option<Render>,
    /// The graph's own AGENTS.md: in its folder, as a path from the
    /// checkout's top.
    pub(super) path: String,
    /// `updated`, `unchanged`, or `skipped` (inside a graph checkout).
    pub(super) action: &'static str,
    /// Reason when `action == "skipped"`.
    pub(super) skipped_reason: Option<String>,
    /// New bytes for AGENTS.md when `action == "updated"`.
    pub(super) agents_new: Option<String>,
    /// Committed/working `.mdkg/context/*.md` edits.
    pub(super) doc_edits: Vec<Edit>,
    pub(super) graph_folder: PathBuf,
    pub(super) graph_folder_id: Option<crate::config::set::DirId>,
    pub(super) registered_graph: Option<scoped::RegisteredCheckout>,
    pub(super) graph_ref: Option<String>,
    pub(super) commit: String,
}

/// [`Planned`], read from the committed graph and (when not in a graph
/// checkout) the graph's own AGENTS.md in `top`; strictly read-only.
fn planned(call: &Call, top: &Path, skipped: Option<String>) -> Result<Planned, GraphError> {
    let snapshot = committed_graph(call)?;
    let now = today(call.clock().now_ms);
    let session = session(&snapshot.config)?;
    let mut render = session
        .as_ref()
        .map(|s| self::render(&snapshot.index, s, now));
    let missing: Vec<&str> = session
        .iter()
        .flat_map(|s| &s.pins)
        .filter(|p| in_force(p, now) && node(&snapshot.index, &p.id).is_none())
        .map(|p| p.id.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(GraphError::not_found(
            Code::ContextStalePin,
            format!(
                "pinned id(s) no longer resolve to a committed node of this graph: {}; nothing \
                 was written",
                missing.join(", ")
            ),
        )
        .with_hint(format!(
            "`{BIN} context prune` or `{BIN} context unpin <id>` removes each"
        )));
    }
    let path = Path::new(&snapshot.graph_root)
        .join(AGENTS_MD)
        .to_string_lossy()
        .into_owned();
    let (action, skipped_reason, agents_new) = if let Some(reason) = skipped {
        ("skipped", Some(reason), None)
    } else {
        let folder = agents_folder(top, &snapshot.graph_root)?;
        let old = agents_text(&folder)?;
        let new = agents_block(
            old.as_deref(),
            render.as_ref().map_or("", |r| &r.text),
            true,
        )?;
        let old = old.unwrap_or_default();
        if let Some(render) = &mut render {
            warn_total(render, new.len());
        }
        if render.is_some() && old != new {
            ("updated", None, Some(new))
        } else {
            ("unchanged", None, None)
        }
    };
    let at = At {
        top: &snapshot.top,
        graph_root: &snapshot.graph_root,
        commit: &snapshot.commit,
    };
    let graph_folder = if snapshot.graph_ref.is_some() {
        agents_folder(top, &snapshot.graph_root)?
    } else {
        agents_folder(&snapshot.graph_checkout, &snapshot.graph_root)?
    };
    let graph_folder_id = snapshot
        .registered_graph
        .as_ref()
        .and_then(|_| crate::config::set::DirId::of_plain_dir(&graph_folder));
    let working = snapshot
        .graph_ref
        .is_none()
        .then_some(graph_folder.as_path());
    let doc_edits = scoped::edits(&at, working, &snapshot.index, session.as_ref(), now, true)?;
    Ok(Planned {
        render,
        path,
        action,
        skipped_reason,
        agents_new,
        doc_edits,
        graph_folder,
        graph_folder_id,
        registered_graph: snapshot.registered_graph,
        graph_ref: snapshot.graph_ref,
        commit: snapshot.commit,
    })
}

/// `context.render`:
/// - With `check == true`: strictly `in_process()`, zero store/lease/lock
///   access, fails with `context.block_differs` if `AGENTS.md` or any
///   generated `.mdkg/context/*.md` differs.
/// - With `check == false`: repairs `.mdkg/context/*.md` via an atomic
///   expected-base commit when needed (including inside a graph checkout,
///   where `agents_md` returns `skipped`), and rewrites `AGENTS.md` between
///   existing markers in regular checkouts under `block_lock`.
pub(crate) fn render_op(call: &Call, req: &RenderRequest) -> Report<RenderData> {
    let initial = in_process(|| -> Result<_, GraphError> {
        let top = agents_top(call)?;
        let skipped = skip_graph_checkout(&top);
        let plan = planned(call, &top, skipped.clone())?;
        Ok((top, skipped, plan))
    });
    let (top, skipped, plan) = match initial {
        Ok(initial) => initial,
        Err(e) => return crate::op::failed(e),
    };
    if plan.doc_edits.is_empty() && plan.agents_new.is_none() {
        let mut diagnostics = Vec::new();
        let data = render_data(plan, &mut diagnostics);
        let mut report = Report::ok(data);
        report.diagnostics = diagnostics;
        return report;
    }
    if req.check {
        let path = plan
            .doc_edits
            .first()
            .filter(|_| plan.agents_new.is_none())
            .map_or(&plan.path, |e| &e.path);
        return crate::op::failed(
            GraphError::new(
                mdkg_graph::ErrorKind::Validation,
                Diagnostic::error(
                    Code::ContextBlockDiffers,
                    format!("{path} differs from the committed session context"),
                ),
            )
            .with_hint(format!(
                "`{BIN} context render` refreshes the context files"
            )),
        );
    }
    let mut diagnostics = Vec::new();
    if !plan.doc_edits.is_empty() {
        let published = match scoped::publish_docs(call, &plan) {
            Ok(report) => report,
            Err(e) => return crate::op::failed(e),
        };
        diagnostics.extend(published.diagnostics);
        if published.failure.is_some() || published.data.is_none() {
            return Report {
                data: None,
                diagnostics,
                failure: published.failure,
                busy: published.busy,
            };
        }
    }
    let final_plan = if skipped.is_none() && plan.agents_new.is_some() {
        let written = in_process(|| -> Result<_, GraphError> {
            let _lock = block_lock(&top)?;
            let plan = planned(call, &top, None)?;
            if let Some(ref new_bytes) = plan.agents_new {
                crate::record::edits::atomic_write(&top.join(&plan.path), new_bytes.as_bytes())
                    .map_err(|e| {
                        GraphError::failure(
                            Code::IoWriteFailed,
                            format!("can't write {}: {e}", plan.path),
                        )
                    })?;
            }
            Ok(plan)
        });
        match written {
            Ok(p) => p,
            Err(e) => {
                let mut report = crate::op::failed(e);
                diagnostics.append(&mut report.diagnostics);
                report.diagnostics = diagnostics;
                return report;
            }
        }
    } else {
        plan
    };
    let data = render_data(final_plan, &mut diagnostics);
    let mut report = Report::ok(data);
    report.diagnostics = diagnostics;
    report
}

fn render_data(plan: Planned, diagnostics: &mut Vec<Diagnostic>) -> RenderData {
    let Some(render) = plan.render else {
        return RenderData {
            configured: false,
            text: String::new(),
            pins: Vec::new(),
            agents_md: None,
        };
    };
    diagnostics.extend(render.with(State::Expired).map(|j| {
        Diagnostic::warning(
            Code::ContextExpiredPin,
            format!(
                "the pin of {} expired after {}, so it isn't rendered",
                j.pin.id,
                j.pin.until.as_deref().unwrap_or_default()
            ),
        )
        .with_hint(format!(
            "`{BIN} context prune` or `{BIN} context unpin {}` removes it",
            j.pin.id
        ))
    }));
    diagnostics.extend(warnings(&render));
    RenderData {
        configured: true,
        text: render.text,
        pins: render.pins,
        agents_md: Some(AgentsMd {
            path: plan.path,
            action: plan.action.into(),
            reason: plan.skipped_reason,
        }),
    }
}

/// `doctor`'s `context` check, on the committed graph of the checkout
/// `folder` is in, in either mode: fails on a pin whose node is stale
/// (expired or not); warns about an expired pin, lines left out, and an
/// AGENTS.md block that isn't the render (edited by hand, or a pin expired
/// since it was written). Skipped with no `context.session`.
pub(crate) fn doctor_check(folder: &Path, projections: &Projections, now_ms: u64) -> Check {
    let render = match snapshot_at(folder).and_then(|s| match s {
        Some(snapshot) => render_of(&snapshot, now_ms),
        None => Ok(None),
    }) {
        Ok(Some(render)) => render,
        Ok(None) => {
            return check(
                KEY,
                Status::Skip,
                "no context.session in the committed config",
            );
        }
        // A config that can't be read fails the config check.
        Err(e) if e.code() == Code::ConfigInvalid => {
            return check(
                KEY,
                Status::Skip,
                "the config check reports context.session",
            );
        }
        Err(e) => {
            return check(
                KEY,
                Status::Warning,
                format!("can't read the committed graph: {}", e.diagnostic.message),
            );
        }
    };
    let ids = |keep: &dyn Fn(&Judged) -> bool| {
        render
            .pins
            .iter()
            .filter(|j| keep(j))
            .map(|j| j.pin.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let stale = ids(&|j| j.stale.is_some());
    if !stale.is_empty() {
        return check(KEY, Status::Error, format!("stale pins: {stale}")).hint(format!(
            "`{BIN} context prune` or `{BIN} context unpin <id>` removes each"
        ));
    }
    let mut warn = Vec::new();
    let expired = ids(&|j| j.state == State::Expired);
    if !expired.is_empty() {
        warn.push(format!("expired pins: {expired}"));
    }
    let left = ids(&|j| j.state == State::LeftOut);
    if !left.is_empty() {
        warn.push(format!(
            "left out to stay within {} bytes: {left}",
            render.max_bytes
        ));
    }
    if projections.agents_md() {
        let top =
            mdkg_git::checked_worktree(folder).map_or_else(|_| folder.to_path_buf(), |c| c.top);
        let text = std::fs::read_to_string(top.join(AGENTS_MD)).unwrap_or_default();
        match block_in(&text) {
            Err(()) => warn.push("AGENTS.md's context block is broken or doubled".into()),
            Ok(None) => warn.push("AGENTS.md has no context block".into()),
            Ok(Some(block)) if block != render.text => warn.push(
                "AGENTS.md's context block isn't the render (edited by hand, or a pin expired \
                 since it was written)"
                    .into(),
            ),
            Ok(Some(_)) => {}
        }
        if text.len() as u64 > render.agents_md_max_bytes {
            warn.push(format!(
                "AGENTS.md is {} bytes, exceeding agents_md_max_bytes ({})",
                text.len(),
                render.agents_md_max_bytes
            ));
        } else if text.len() as u64 > render.warn_bytes {
            warn.push(format!(
                "AGENTS.md is {} bytes, exceeding warn_bytes ({})",
                text.len(),
                render.warn_bytes
            ));
        }
    }
    let in_force = render.with(State::InForce).count();
    if warn.is_empty() {
        return check(KEY, Status::Ok, format!("{in_force} pin(s) in force"));
    }
    check(KEY, Status::Warning, warn.join("; ")).hint(format!(
        "`{BIN} context prune` drops expired pins and rewrites the block; `{BIN} context render` \
         refreshes it"
    ))
}
