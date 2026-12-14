//! A dated handover pack assembled from committed graph context and read-only coordination data.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use mdkg_coord::{Coordinator, HELD_BY_SESSION, Status};
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::mail::Message;
use mdkg_coord_sqlite::mail_list::{self, ListQuery, ListState};
use mdkg_format::{Code, time::rfc3339};
use mdkg_graph::{GraphError, Index, IndexNode, committed, resolve::Resolution};
use mdkg_index::{pack, resolve};
use serde_json::{Value, json};

use crate::Call;
use crate::context::{ShowRequest, State};
use crate::mail::{self, actor};
use crate::queue::{self, ListRequest};

const GRAPH_TOKENS: usize = 12_000;
const RULE_TOKENS: usize = 6_000;
const ESCALATION_LIMIT: usize = 40;
const RECEIPT_LIMIT: usize = 12;
const ROW_LIMIT: usize = 50;
const OMITTED: &str = "\nSome content omitted by the pack budget.\n";

pub(super) enum Seed<'a> {
    Active,
    Goal(&'a str),
    Checkpoint(&'a str),
}

impl Seed<'_> {
    fn resolve<'a>(&self, index: &'a Index) -> Result<&'a IndexNode, GraphError> {
        let (id, kind) = match self {
            Self::Active => return select(index, None),
            Self::Goal(id) => (*id, "goal"),
            Self::Checkpoint(id) => (*id, "checkpoint"),
        };
        let node = select(index, Some(id))?;
        if node.node_type != kind || matches!(self, Self::Checkpoint(_)) && node.id != id {
            return Err(super::invalid(format!(
                "expected a {kind} ID for orientation"
            )));
        }
        Ok(node)
    }
}

pub(super) fn check_pin(call: &Call, checkpoint: &str) -> Result<(), GraphError> {
    let (index, _) = committed_inputs(call)?;
    Seed::Checkpoint(checkpoint).resolve(&index).map(drop)
}

/// The caller binds a committed tip before rendering.
pub(super) fn live(
    call: &Call,
    seed: Seed<'_>,
    budget: usize,
    mailed: bool,
) -> Result<String, GraphError> {
    // context.show can build its own committed index. Drop that index
    // before opening the graph pack's index, especially on large graphs.
    let context = pins(call);
    let (index, config) = committed_inputs(call)?;
    let seed = seed.resolve(&index)?;
    let now = call.now_ms();
    let mut out = Output::new(budget, mailed);
    let header = format!(
        "# Start pack\n\nSnapshot {} · seed `{}`\n",
        rfc3339(now),
        seed.id
    );
    if !out.push(&header) {
        return Err(GraphError::usage(
            Code::UsageBadLimit,
            "the budget is too small for the start pack header",
        ));
    }

    graph_pack(&mut out, &index, seed);
    let mut sections = vec![context];
    sections.extend(coordination(call, now, &config));
    sections.push(work_queue(call));
    sections.push(rules(&index, out.remaining()));
    // Show source status before content can consume the budget. A readable
    // empty source has a section of its own, distinct from a read failure.
    for section in &sections {
        if let Some(code) = section.unavailable {
            out.push(&format!(
                "- {} unavailable (`{}`).\n",
                section.title,
                code.as_str()
            ));
        }
    }
    for section in sections {
        out.section(section);
    }

    let rendered = out.finish();
    if mailed {
        mail::check_body(&json!([{"kind":"text","text":rendered}]))?;
    }
    Ok(rendered)
}

/// Use a tip-bound call's immutable graph when the cache is stale or
/// absent. Otherwise resolve and read the live authority commit, never
/// the mutable checkout or cached graph files.
fn committed_inputs(call: &Call) -> Result<(Cow<'_, Index>, Value), GraphError> {
    if let Some(tip) = call.tip() {
        return Ok((
            Cow::Borrowed(tip.index()),
            committed_config(tip.top(), tip.commit(), "", committed::DEFAULT_DIR)?,
        ));
    }
    let authority = mdkg_session::orchestration::authority_graph_checked(call.folder())
        .map_err(mdkg_session::RunError::into_graph_error)?;
    if let Some(found) = authority {
        let (_, index) = crate::graph_ref::committed_graph(
            call.folder(),
            &found.top,
            &found.authority.commit,
            &found.graph_root,
            &found.dir,
        )?;
        return Ok((Cow::Owned(index), found.authority.config));
    }

    // An unregistered checkout normally resolves as checkout:HEAD. If
    // the authority reader has no answer, only a committed HEAD can supply
    // one; never reach for an uncommitted goal or config.
    let top = call.top();
    let commit = crate::leases::status::commit_named(top, "HEAD")
        .map_err(crate::store::git_error)?
        .ok_or_else(no_graph)?;
    let root = call
        .folder()
        .strip_prefix(top)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| {
            GraphError::failure(
                Code::ConfigInvalid,
                "the graph root is outside the checkout",
            )
        })?;
    let dir = committed::DEFAULT_DIR;
    let config = committed_config(top, &commit, root, dir)?;
    let (_, index) = crate::graph_ref::committed_graph(call.folder(), top, &commit, root, dir)?;
    Ok((Cow::Owned(index), config))
}

fn no_graph() -> GraphError {
    GraphError::not_found(Code::NodeNotFound, "no committed graph to orient from")
}

fn committed_config(top: &Path, commit: &str, root: &str, dir: &str) -> Result<Value, GraphError> {
    let file =
        committed::config_file_if_present_dir(top, commit, root, dir)?.ok_or_else(no_graph)?;
    serde_json::from_slice(&file.bytes)
        .map_err(|error| GraphError::failure(Code::ConfigUnreadable, error.to_string()))
}

fn graph_pack(out: &mut Output, index: &Index, seed: &IndexNode) {
    const HEADING: &str = "\n## Graph pack\n\n";
    const ROOM: usize = HEADING.len() + 60;
    // Put the graph pack first while leaving room for live coordination.
    let room = (out.remaining().saturating_mul(2) / 3).min(GRAPH_TOKENS * 4);
    let mail_room = if out.mailed {
        out.mail_remaining() * 2 / 3
    } else {
        usize::MAX
    };
    let mut budget = room.min(mail_room).saturating_sub(ROOM) / 4;
    if budget >= pack::MIN_BUDGET {
        let ranked = pack::rank(index, &[(seed.qid.clone(), 1.0)]);
        while budget >= pack::MIN_BUDGET {
            let packed = pack::build(
                index,
                &ranked,
                pack::Options {
                    profile: pack::Profile::Standard,
                    budget,
                    max_nodes: crate::pack::DEFAULT_MAX_NODES,
                },
            );
            let mut section = format!("{HEADING}{}", packed.markdown);
            if packed.omitted > 0 || packed.nodes.iter().any(|node| node.cut) {
                section.push_str(&format!(
                    "\nGraph context cut or omitted ({} nodes omitted).\n",
                    packed.omitted
                ));
            }
            let shown = crate::shown::shown_body(&section);
            if shown.len() <= room && (!out.mailed || json_text_bytes(&shown) <= mail_room) {
                out.push_shown(&shown);
                return;
            }
            // Terminal and JSON escaping can expand a graph that fits raw.
            budget /= 2;
        }
    }
    // A 64-token overall budget can be smaller than pack's own minimum
    // after the snapshot header and omission notice.
    out.push("\nGraph context omitted at this budget.\n");
}

fn select<'a>(index: &'a Index, handle: Option<&str>) -> Result<&'a IndexNode, GraphError> {
    if let Some(handle) = handle {
        let resolution = resolve::resolve_handle(index, handle, None);
        if let Resolution::Ok(qid) = &resolution
            && let Some(node) = index.get(qid)
        {
            return Ok(node);
        }
        return Err(resolve::handle_error(
            index,
            "orientation seed",
            handle,
            &resolution,
            None,
        ));
    }
    crate::goals::active_goals(index)
        .into_iter()
        .filter(|node| {
            !matches!(node.status.as_deref(), Some("done" | "archived"))
                && crate::goals::withdrawn(node).is_none()
        })
        .min_by(|a, b| {
            a.priority
                .unwrap_or(i64::MAX)
                .cmp(&b.priority.unwrap_or(i64::MAX))
                .then(a.id.cmp(&b.id))
        })
        .ok_or_else(|| {
            GraphError::not_found(
                Code::NodeNotFound,
                "no handover pin or eligible active goal to orient from",
            )
            .with_hint("select a committed goal with `orient --goal <id>`")
        })
}

struct Section {
    title: &'static str,
    rows: Vec<String>,
    notes: Vec<String>,
    unavailable: Option<Code>,
}

impl Section {
    fn new(title: &'static str) -> Self {
        Self {
            title,
            rows: Vec::new(),
            notes: Vec::new(),
            unavailable: None,
        }
    }

    fn unavailable(title: &'static str, error: &GraphError) -> Self {
        Self {
            unavailable: Some(error.diagnostic.code),
            ..Self::new(title)
        }
    }

    fn truncated(&mut self, limit: usize) {
        self.notes
            .push(format!("Further rows omitted (limit {limit})."));
    }
}

fn pins(call: &Call) -> Section {
    let mut section = Section::new("Context pins");
    let shown = crate::context::show(call, &ShowRequest::default());
    let Some(data) = shown.data else {
        section.unavailable = shown
            .diagnostics
            .first()
            .map(|d| d.code)
            .or(Some(Code::ConfigUnreadable));
        return section;
    };
    for pin in data.pins {
        let id = pin.pin.id;
        match pin.state {
            State::InForce => {
                let title = pin.title.unwrap_or_default();
                let until = pin.pin.until.as_deref().unwrap_or("permanent");
                section.rows.push(format!(
                    "- `{id}` · {} · {} · {until}",
                    pin.heading,
                    line(&title)
                ));
            }
            State::Expired => {}
            State::Stale => section.notes.push(format!(
                "Stale pin `{id}` ({}).",
                pin.stale.as_deref().unwrap_or("unavailable")
            )),
            State::LeftOut => section
                .notes
                .push(format!("Pin `{id}` omitted by the context limit.")),
        }
    }
    section
}

fn rules(index: &Index, mut room: usize) -> Section {
    let mut rules: Vec<_> = index
        .nodes
        .iter()
        .filter(|node| node.node_type == "rule")
        .collect();
    rules.sort_by(|a, b| a.id.cmp(&b.id));
    let mut section = Section::new("Graph rules");
    let full = rules
        .iter()
        .try_fold(0usize, |bytes, rule| {
            let next =
                bytes.saturating_add(rule.body.len() + rule.id.len() + rule.title.len() + 12);
            (next <= RULE_TOKENS * 4).then_some(next)
        })
        .is_some();
    if !full {
        section
            .notes
            .push("Rule bodies omitted above 6,000 tokens.".into());
    }
    let mut omitted = 0usize;
    for rule in rules {
        let heading = format!("- `{}` · {}", rule.id, line(&rule.title));
        let body = if full { rule.body.trim_end() } else { "" };
        let size = heading.len() + body.len() + 3;
        if size > room {
            omitted += 1;
            continue;
        }
        room -= size;
        section.rows.push(if body.is_empty() {
            heading
        } else {
            format!("{heading}\n\n{body}")
        });
    }
    if omitted > 0 {
        section
            .notes
            .push(format!("{omitted} rule rows omitted by the pack budget."));
    }
    section
}

/// Runs `read` on the coordinator, read-only: an idle WAL store is read on
/// a locked immutable connection and gains no `-wal` or `-shm` (B3).
/// `Ok(None)` when there's no store. `read` may run more than once on
/// contention.
fn read_store<T>(
    call: &Call,
    read: impl FnMut(&mut Store) -> Result<T, GraphError>,
) -> Result<Option<T>, GraphError> {
    let path = call.graph()?.store()?;
    crate::store::unreachable_store(path)?;
    call.read_store_at(path, Some(call.folder()), read)
}

fn work_queue(call: &Call) -> Section {
    let mut section = Section::new("Pending work queue");
    let report = queue::list_with_store(
        call,
        &ListRequest {
            pending: true,
            limit: Some(ROW_LIMIT as i64),
            ..ListRequest::default()
        },
        |list| read_store(call, list),
    );
    let Some(data) = report.data else {
        section.unavailable = report
            .diagnostics
            .first()
            .map(|d| d.code)
            .or(Some(Code::CoordStoreFailed));
        return section;
    };
    for item in data.items {
        let assignee = item
            .claimed_by
            .as_deref()
            .or(item.agent.as_deref())
            .unwrap_or("unassigned");
        section.rows.push(format!(
            "- `{}` · {} · {} · `{}` · handler {} · {}",
            item.item,
            item.state,
            line(&item.kind),
            line(&item.subject),
            line(&item.handler),
            line(assignee),
        ));
    }
    if data.truncated {
        section.truncated(ROW_LIMIT);
    }
    section
}

fn line(text: &str) -> String {
    const PREVIEW: usize = 240;
    let mut out = String::new();
    for word in text.split_whitespace() {
        let available = PREVIEW - out.len();
        let separator = usize::from(!out.is_empty());
        if word.len() + separator > available {
            if available > separator {
                if separator > 0 {
                    out.push(' ');
                }
                let end = word.floor_char_boundary(available - separator);
                out.push_str(&word[..end]);
            }
            out.push('…');
            break;
        }
        if separator > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn coordination(call: &Call, now: u64, config: &serde_json::Value) -> [Section; 4] {
    const HOLDERS: &str = "Live leases and turns";
    const QUESTIONS: &str = "Unanswered mail";
    const ESCALATIONS: &str = "Open escalations";
    const RECEIPTS: &str = "Newest receipts";
    let path = match call.graph().and_then(|graph| graph.store()) {
        Ok(path) => path,
        Err(error) => {
            return [HOLDERS, QUESTIONS, ESCALATIONS, RECEIPTS]
                .map(|title| Section::unavailable(title, &error));
        }
    };
    let reader = actor::reader(call, None);
    // The role grant reads no store: it's asked once, and only when needed.
    let granted = std::cell::OnceCell::new();
    // The coordinator's state and, for a known reader, its unanswered mail,
    // in one read of the store.
    let read = read_store(call, |store| {
        let state = store.coordinator().map_err(crate::store::store_error)?;
        let Ok(actor) = &reader else {
            return Ok((state, None));
        };
        let holds_role = live_leases(&state, now)
            .any(|lease| &lease.owner == actor && lease.scope.as_str() == mail::role::ROLE);
        let can_read_orchestrator = actor != "orchestrator"
            && holds_role
            && *granted.get_or_init(|| {
                actor::role_grant(call, actor, "reading the orchestrator mailbox by role").is_ok()
            });
        store.set_ack_grace_days(
            mail::ack_grace_days(config).unwrap_or(mail::DEFAULT_ACK_GRACE_DAYS),
        );
        let unanswered = questions(QUESTIONS, call, store, actor, can_read_orchestrator);
        Ok((state, Some((unanswered, can_read_orchestrator))))
    });
    let (state, unanswered) = match read {
        Ok(Some(read)) => read,
        Ok(None) => {
            return [HOLDERS, QUESTIONS, ESCALATIONS, RECEIPTS].map(Section::new);
        }
        Err(error) => {
            return [HOLDERS, QUESTIONS, ESCALATIONS, RECEIPTS]
                .map(|title| Section::unavailable(title, &error));
        }
    };
    let leases = holders(HOLDERS, &state, now);
    let actor = match reader {
        Ok(actor) => actor,
        Err(error) => {
            return [
                leases,
                Section::unavailable(QUESTIONS, &error),
                Section::unavailable(ESCALATIONS, &error),
                Section::unavailable(RECEIPTS, &error),
            ];
        }
    };
    // A known reader's mail was read with the state.
    let (unanswered, can_read_orchestrator) =
        unanswered.unwrap_or_else(|| (Section::new(QUESTIONS), false));

    let roles: BTreeSet<_> = live_leases(&state, now)
        .filter(|lease| lease.owner == actor && lease.scope.as_str().starts_with("role:"))
        .map(|lease| lease.scope.as_str())
        .collect();
    let mut mailboxes = vec![(actor.as_str(), None)];
    mailboxes.extend(roles.iter().map(|role| (*role, Some(*role))));
    if can_read_orchestrator {
        mailboxes.push(("orchestrator", Some(mail::role::ROLE)));
    }

    [
        leases,
        unanswered,
        recent(
            path,
            call,
            &actor,
            &mailboxes,
            ESCALATIONS,
            "fault",
            ESCALATION_LIMIT,
        ),
        recent(
            path,
            call,
            &actor,
            &mailboxes,
            RECEIPTS,
            "receipt",
            RECEIPT_LIMIT,
        ),
    ]
}

fn live_leases(state: &Coordinator, now: u64) -> impl Iterator<Item = &mdkg_coord::Lease> {
    state.leases().filter(move |lease| {
        lease.confirmed && lease.status == Status::Active && lease.deadline > now
    })
}

fn holders(title: &'static str, state: &Coordinator, now: u64) -> Section {
    let mut rows: Vec<_> = live_leases(state, now).collect();
    // Running turns come first. Their lease owner is the launcher.
    rows.sort_by(|a, b| {
        let scope_a = a.scope.as_str();
        let scope_b = b.scope.as_str();
        (!scope_a.starts_with("run:"), scope_a, &a.id).cmp(&(
            !scope_b.starts_with("run:"),
            scope_b,
            &b.id,
        ))
    });
    let mut section = Section::new(title);
    if rows.len() > ROW_LIMIT {
        section.truncated(ROW_LIMIT);
    }
    for lease in rows.into_iter().take(ROW_LIMIT) {
        let until = if lease.deadline == HELD_BY_SESSION {
            String::from("until session ends")
        } else {
            format!("until {}", rfc3339(lease.deadline))
        };
        section.rows.push(format!(
            "- `{}` · `{}` · holder {} · {until}",
            lease.id,
            line(lease.scope.as_str()),
            line(&lease.owner)
        ));
    }
    section
}

fn questions(
    title: &'static str,
    call: &Call,
    store: &mut Store,
    actor: &str,
    orchestrator: bool,
) -> Section {
    let clock = || call.now_ms();
    let read = |store: &mut Store, mailbox: Option<&str>| {
        store.pending_for_actor_in(actor, mailbox, 0, ROW_LIMIT, clock)
    };
    let mut section = Section::new(title);
    let mut messages = Vec::new();
    let mut more = false;
    for mailbox in [None]
        .into_iter()
        .chain(orchestrator.then_some(Some("orchestrator")))
    {
        match read(store, mailbox) {
            Ok((page, _)) => {
                messages.extend(page.messages);
                more |= page.more;
            }
            Err(error) if mailbox.is_some() => {
                section.notes.push(format!(
                    "Orchestrator mailbox unavailable (`{}`).",
                    mail::mail_error(error).diagnostic.code.as_str()
                ));
            }
            Err(error) => return Section::unavailable(title, &mail::mail_error(error)),
        }
    }
    messages.sort_by_key(|message| message.seq);
    messages.dedup_by_key(|message| message.seq);
    if more || messages.len() > ROW_LIMIT {
        section.truncated(ROW_LIMIT);
    }
    section.rows = messages.iter().take(ROW_LIMIT).map(message_row).collect();
    section
}

fn recent(
    path: &Path,
    call: &Call,
    actor: &str,
    mailboxes: &[(&str, Option<&str>)],
    title: &'static str,
    kind: &str,
    limit: usize,
) -> Section {
    let mut section = Section::new(title);
    let mut rows = BTreeMap::new();
    let mut more = false;
    for &(mailbox, role) in mailboxes {
        let query = ListQuery {
            kinds: vec![kind.to_owned()],
            to: vec![mailbox.to_owned()],
            state: if kind == "fault" {
                ListState::Unacked
            } else {
                ListState::Any
            },
            newest_first: true,
            local_only: true,
            now_ms: call.now_ms(),
            limit,
            ..ListQuery::default()
        };
        let result = match role {
            Some(role) => {
                mail_list::read_list_as_holder(path, &query, actor, role, || call.now_ms())
            }
            None => mail_list::read_list(path, &query),
        };
        match result {
            Ok(page) => {
                for message in page.messages {
                    rows.entry(message.seq)
                        .or_insert_with(|| message_row(&message));
                    if rows.len() > limit {
                        let _ = rows.pop_first();
                        more = true;
                    }
                }
                more |= page.more;
            }
            Err(error) if role.is_some() => section.notes.push(format!(
                "Mailbox `{mailbox}` unavailable (`{}`).",
                mail::mail_error(error).diagnostic.code.as_str()
            )),
            Err(error) => return Section::unavailable(title, &mail::mail_error(error)),
        }
    }
    if more {
        section.truncated(limit);
    }
    section.rows = rows.into_values().rev().collect();
    section
}

fn message_row(message: &Message) -> String {
    let snippet = message.parts.as_ref().and_then(|parts| {
        parts.as_array()?.iter().find_map(|part| {
            let text = part.get("text")?.as_str()?;
            text.lines().map(str::trim).find(|text| !text.is_empty())
        })
    });
    let summary = match (&message.parts, snippet) {
        (None, _) => String::from(" · body unavailable"),
        (_, Some(s)) => {
            let mut excerpt = s.chars().take(120).collect::<String>();
            if excerpt.len() < s.len() {
                excerpt.push('…');
            }
            format!(" · {}", line(&excerpt))
        }
        _ => String::new(),
    };
    format!(
        "- `{}` · {} · {} · {}{summary}",
        message.message_id,
        message.kind,
        message.sender,
        rfc3339(message.sent_ms),
    )
}

struct Output {
    text: String,
    byte_limit: usize,
    mail_bytes: usize,
    mailed: bool,
    omitted: bool,
}

impl Output {
    fn new(budget: usize, mailed: bool) -> Self {
        Self {
            text: String::new(),
            byte_limit: budget.saturating_mul(4),
            mail_bytes: r#"[{"kind":"text","text":""}]"#.len(),
            mailed,
            omitted: false,
        }
    }

    fn remaining(&self) -> usize {
        self.byte_limit
            .saturating_sub(self.text.len())
            .saturating_sub(OMITTED.len())
    }

    fn mail_remaining(&self) -> usize {
        (mail::MAX_BODY as usize).saturating_sub(self.mail_bytes + json_text_bytes(OMITTED))
    }

    fn fits(&self, text: &str) -> bool {
        text.len() <= self.remaining()
            && (!self.mailed || json_text_bytes(text) <= self.mail_remaining())
    }

    fn push(&mut self, text: &str) -> bool {
        self.push_shown(&crate::shown::shown_body(text))
    }

    fn push_shown(&mut self, text: &str) -> bool {
        if !self.fits(text) {
            self.omitted = true;
            return false;
        }
        if self.mailed {
            self.mail_bytes += json_text_bytes(text);
        }
        self.text.push_str(text);
        true
    }

    fn section(&mut self, section: Section) {
        if section.unavailable.is_some() {
            return;
        }
        if !self.push(&format!("\n## {}\n\n", section.title)) {
            return;
        }
        if section.rows.is_empty() && section.notes.is_empty() {
            self.push("None.\n");
        }
        for line in section.notes.into_iter().chain(section.rows) {
            self.push(&format!("{line}\n"));
        }
    }

    fn finish(mut self) -> String {
        if self.omitted {
            self.text.push_str(OMITTED);
        }
        self.text
    }
}

fn json_text_bytes(text: &str) -> usize {
    serde_json::to_string(text)
        .expect("a Rust string always serializes")
        .len()
        - 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal(id: &str, priority: i64, status: &str, state: &str, tags: &[&str]) -> IndexNode {
        let mut node = IndexNode {
            id: id.into(),
            legacy_id: None,
            identity: None,
            qid: format!("main:{id}"),
            ws: "main".into(),
            node_type: "goal".into(),
            title: format!("Goal {id}"),
            status: Some(status.into()),
            priority: Some(priority),
            created: String::new(),
            updated: String::new(),
            tags: tags.iter().map(|tag| (*tag).into()).collect(),
            owners: Vec::new(),
            links: Vec::new(),
            artifacts: Vec::new(),
            refs: Vec::new(),
            aliases: Vec::new(),
            skills: Vec::new(),
            scope: Vec::new(),
            attributes: mdkg_format::Frontmatter::default(),
            extensions: mdkg_format::Frontmatter::default(),
            path: format!(".mdkg/work/{id}.md"),
            edges: Default::default(),
            body: String::new(),
        };
        node.attributes.insert(
            "goal_state",
            mdkg_format::frontmatter::Value::String(state.into()),
        );
        node
    }

    #[test]
    fn explicit_seed_wins_and_fallback_uses_active_priority_then_id() {
        let index = Index::assemble(
            vec![
                goal("goal-1", 0, "done", "active", &[]),
                goal("goal-2", 0, "todo", "active", &["archived"]),
                goal("goal-3", 0, "todo", "paused", &[]),
                goal("goal-7", 0, "archived", "active", &[]),
                goal("goal-4", 4, "todo", "active", &[]),
                goal("goal-6", 2, "todo", "active", &[]),
                goal("goal-5", 2, "todo", "active", &[]),
            ],
            vec!["main".into()],
        );
        assert_eq!(select(&index, None).unwrap().id, "goal-5");
        assert_eq!(select(&index, Some("goal-4")).unwrap().id, "goal-4");
        assert!(select(&index, Some("goal-99")).is_err());
        assert!(select(&Index::default(), None).is_err());
    }

    #[test]
    fn graph_section_stays_within_twelve_thousand_tokens_after_escaping() {
        let mut node = goal("goal-1", 1, "todo", "active", &[]);
        node.body = "readable text \u{202e}\n".repeat(5000);
        let index = Index::assemble(vec![node], vec!["main".into()]);
        let mut out = Output::new(30_000, false);
        graph_pack(&mut out, &index, &index.nodes[0]);
        let section = out.finish();
        assert!(section.contains("readable text"));
        assert!(section.contains("omitted"));
        assert!(section.len() <= GRAPH_TOKENS * 4);
    }

    #[test]
    fn preview_bounds_long_multibyte_words() {
        let preview = line(&format!("  first  {}", "éé".repeat(100_000)));
        assert!(preview.starts_with("first é"));
        assert!(preview.ends_with('…'));
        assert!(preview.len() <= 243);
    }

    #[test]
    fn pack_limits_include_escaping_and_the_omission_notice() {
        let mut out = Output::new(20_000, true);
        assert!(out.push("# Orientation\n"));
        assert!(out.push("line\t\u{1b}\u{202e}\n"));
        assert!(out.text.contains("line\t\\u{1b}\\u{202e}\n"));
        let quotes = "\\\"`\t\n".repeat(500);
        while out.push(&quotes) {}
        let rendered = out.finish();
        assert!(rendered.ends_with(OMITTED));
        assert!(pack::estimate_tokens(&rendered) <= 20_000);
        assert!(mail::check_body(&json!([{"kind":"text","text":rendered}])).is_ok());

        let mut small = Output::new(64, false);
        assert!(small.push("# Orientation\n"));
        assert!(!small.push(&"é".repeat(125)));
        let rendered = small.finish();
        assert!(rendered.ends_with(OMITTED));
        assert!(pack::estimate_tokens(&rendered) <= 64);
    }
}
