//! Entry updates and the per-operation adapters.
use super::*;

/// One op line: its object, or the code it was refused with.
type OpLine = Result<Map<String, Value>, String>;

/// `entry update`: op objects on a node, each in its own savepoint of
/// one transaction, so a refused line doesn't stop the others.
pub(crate) fn update(call: &Call, req: &UpdateRequest) -> Report<UpdateData> {
    let bad = || Err("entry.bad_op".to_string());
    let lines: Vec<OpLine> = match &req.op {
        Value::Object(m) => vec![Ok(m.clone())],
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Object(m) => Ok(m.clone()),
                _ => bad(),
            })
            .collect(),
        _ => vec![bad()],
    };
    let single = req.op.is_object();
    report(apply(call, &req.node, lines).map(|mut r| {
        if single {
            refusal_diagnostics(&mut r);
        }
        r
    }))
}

/// A one-object request's refusal in full: the refused line's diagnostic
/// (its message and hint) joins the envelope's diagnostics, as a one-op
/// command's refusal does, while its result keeps the code. A list's
/// refusals stay codes per line.
fn refusal_diagnostics(r: &mut Report<UpdateData>) {
    let Some(data) = r.data.as_mut() else {
        return;
    };
    for result in data.results.iter_mut().filter(|res| !res.ok) {
        let full = published(result.refusal.take(), result);
        r.diagnostics.push(*full.diagnostic);
    }
}

/// Applies op objects on `node_handle` as the call's actor.
fn apply(
    call: &Call,
    node_handle: &str,
    lines: Vec<OpLine>,
) -> Result<Report<UpdateData>, GraphError> {
    let repo = Repo::of_call(call)?;
    let actor = repo.actor(call.actor().map(str::to_owned));
    // The store classes the actor inside the op's transaction
    // (`Env::definitions`); this is only the starting value.
    let class = if crate::actor::is_person(&actor) {
        Class::Person
    } else {
        Class::Other
    };
    let now = call.clock().now_ms;
    let mut results: Vec<OpResult> = Vec::new();
    let mut ops: Vec<(usize, Op)> = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        let parsed = line.map_err(|code| (code, None)).and_then(|obj| {
            check_secrets(&obj).map_err(|e| (e.code().as_str().to_string(), Some(e)))?;
            Op::from_object(&obj).map_err(|e| {
                let code = e.code().unwrap_or("entry.bad_op").to_string();
                let op = obj.get("op").and_then(Value::as_str);
                (code, Some(op_failure(e, op)))
            })
        });
        match parsed {
            Ok(op) => ops.push((i + 1, op)),
            Err((code, refusal)) => results.push(OpResult {
                line: i + 1,
                ok: false,
                code: Some(code),
                changed: Vec::new(),
                existing: None,
                unverified: Vec::new(),
                refusal,
            }),
        }
    }
    // A head-checked op takes its node only by its full id, refused before
    // any node is read; the op parser holds the op's own handles to the same
    // rule.
    if ops.iter().any(|(_, op)| op.action.checks_head()) && !entries::op::is_full_id(node_handle) {
        return Err(entry_failure(EntryError::ShortHandle("node".into())));
    }
    // A person's ruling (`for`) is refused inside an agent's turn. The
    // caller's own turn counts, whoever `--as` names: its turn mark, a
    // live turn of the named actor, or a launcher among the calling
    // process's ancestors, as every person check outside the store judges
    // it ([`crate::mail::actor::outside_turns`]); one that can't be ruled
    // out refuses. The store then refuses the op as made inside a turn.
    let in_a_turn = ops.iter().any(|(_, op)| op.delegation.is_some())
        && crate::mail::actor::outside_turns(call, &actor).is_err();
    let open = || self::store(call);
    let mut inputs = inputs(call, &open);
    inputs.turn_marked |= in_a_turn;
    let all_fix = ops
        .iter()
        .all(|(_, op)| matches!(op.action, entries::op::Action::Fix { .. }));
    let preflight = if ops.is_empty() {
        let env = RepoEnv::new(&repo, &inputs)?;
        let (link, _, notes) = op_nodes(&env, node_handle, &ops)?;
        Some((link, notes, Vec::new()))
    } else if all_fix {
        let pre = call.graph()?.open_fix_preflight_store()?;
        let mut env = RepoEnv::new(&repo, &inputs)?;
        let (link, graph_link, mut notes) = op_nodes(&env, node_handle, &ops)?;
        let changes = make_changes(&ops, &actor, class, &link, &graph_link, now);
        let out = match &pre {
            None => Some(
                changes
                    .iter()
                    .map(|c| Ok(Err(absent_fix_refusal(c, &env)?)))
                    .collect::<Result<Vec<_>, GraphError>>()?,
            ),
            Some(pre) => {
                env.set_store(&pre.store);
                pre.store
                    .entry_preflight_fix(&changes, &env)
                    .map_err(entry_failure)?
            }
        };
        out.map(|outcomes| {
            notes.extend(env.take_notes());
            (link, notes, outcomes)
        })
    } else {
        None
    };
    let (link, notes, outcomes) = match preflight {
        Some(done) => done,
        None => {
            let held = self::store(call)?;
            let mut store = self::store(call)?;
            held.set_no_ckpt_on_close(true)
                .map_err(|e| entry_failure(EntryError::Store(e)))?;
            store
                .set_no_ckpt_on_close(true)
                .map_err(|e| entry_failure(EntryError::Store(e)))?;
            let mut env = RepoEnv::new(&repo, &inputs)?;
            env.set_store(&held);
            let (link, graph_link, mut notes) = op_nodes(&env, node_handle, &ops)?;
            let changes = make_changes(&ops, &actor, class, &link, &graph_link, now);
            let outcomes = store
                .entry_apply_each(&changes, &env)
                .map_err(entry_failure)?;
            if outcomes
                .iter()
                .any(|r| r.as_ref().is_ok_and(|a| !a.changed.is_empty()))
            {
                held.set_no_ckpt_on_close(false)
                    .map_err(|e| entry_failure(EntryError::Store(e)))?;
            }
            notes.extend(env.take_notes());
            (link, notes, outcomes)
        }
    };
    for ((line, _), outcome) in ops.iter().zip(outcomes) {
        results.push(match outcome {
            Ok(a) => OpResult {
                line: *line,
                ok: true,
                code: None,
                changed: changed_out(&a),
                existing: a.existing.clone(),
                unverified: unverified_out(&link.id, &a),
                refusal: None,
            },
            Err(e) => {
                if e.code().is_none() {
                    return Err(entry_failure(e));
                }
                OpResult {
                    line: *line,
                    ok: false,
                    code: e.code().map(str::to_string),
                    changed: Vec::new(),
                    existing: None,
                    unverified: Vec::new(),
                    refusal: Some(entry_failure(e)),
                }
            }
        });
    }
    results.sort_by_key(|r| r.line);
    Ok(with_notes(
        UpdateData {
            node: link.id,
            results,
        },
        notes,
    ))
}

fn make_changes<'a>(
    ops: &'a [(usize, Op)],
    actor: &'a str,
    class: Class,
    link: &'a NodeLink,
    graph_link: &'a NodeLink,
    now_ms: u64,
) -> Vec<Change<'a>> {
    ops.iter()
        .map(|(_, op)| Change {
            op,
            actor,
            class,
            node: Some(if op.action.checks_head() {
                graph_link
            } else {
                link
            }),
            message: None,
            turn: None,
            now_ms,
        })
        .collect()
}

fn absent_fix_refusal(c: &Change<'_>, env: &RepoEnv<'_>) -> Result<EntryError, GraphError> {
    if c.class == Class::Person && env.in_turn(c.actor).map_err(entry_failure)? {
        return Ok(EntryError::NotAllowed {
            class: c.class,
            op: "fix".into(),
        });
    }
    let fallback = c.node.map(|n| n.id.clone()).unwrap_or_default();
    let entries::op::Action::Fix {
        entry,
        commits,
        supersede,
        repoint,
        paths,
        ..
    } = &c.op.action
    else {
        return Ok(EntryError::NotFound(fallback));
    };
    if repoint.is_some() && (*supersede || !commits.is_empty() || !paths.is_empty()) {
        return Ok(EntryError::BadOp("repoint".into()));
    }
    let id = match entry.node.as_deref().or(c.op.node.as_deref()) {
        Some(h) => match env.node(h) {
            Ok(n) => n.id,
            Err(e) => return Ok(e),
        },
        None => fallback,
    };
    Ok(EntryError::NotFound(format!("{id}#{}", entry.id)))
}

/// The node `handle` names for `ops`: in this checkout for the ops that
/// don't check the reviewer's head, on the graph authority, by its full id
/// alone, for those that do ([`RepoEnv::resolve_head_checked`]), each read
/// only when an op needs it. The first is the call's node, the second the
/// head-checked ops' (the same link when only one kind is given). A full id
/// names one UUID wherever it's read, so the two never differ.
fn op_nodes(
    env: &RepoEnv<'_>,
    handle: &str,
    ops: &[(usize, Op)],
) -> Result<(NodeLink, NodeLink, Vec<Diagnostic>), GraphError> {
    let graph = ops.iter().any(|(_, op)| op.action.checks_head());
    let local = !graph || ops.iter().any(|(_, op)| !op.action.checks_head());
    let mut notes = Vec::new();
    let mut read = |found: Result<(mdkg_graph::IndexNode, Vec<Diagnostic>), GraphError>| {
        let (node, more) = found?;
        notes.extend(more);
        node_link(&node)
    };
    let there = graph
        .then(|| read(env.resolve_head_checked(handle)))
        .transpose()?;
    let here = match &there {
        Some(t) if !local => t.clone(),
        _ => read(env.resolve(handle))?,
    };
    let there = there.unwrap_or_else(|| here.clone());
    // Pin the authority and checkout indexes before acquiring the SQLite
    // writer. A lookup failure keeps its original graph diagnostic.
    if ops.iter().any(|(_, op)| {
        matches!(
            op.action,
            entries::op::Action::Req { .. }
                | entries::op::Action::ReviewVerdict { .. }
                | entries::op::Action::ReviewReceipt { .. }
                | entries::op::Action::Attest { .. }
                | entries::op::Action::Residual { .. }
        )
    }) {
        env.prepare_terms(&here)?;
    }
    Ok((here, there, notes))
}

/// The field an op command's entry argument fills.
pub fn entry_key(op: &str) -> &'static str {
    match op {
        "req" => "req",
        "review.complete" => "round",
        _ => "entry",
    }
}

/// Whether the ledger op `op` takes the field `field`: what an op
/// command's help lists ([`entries::op::op_fields`]).
pub fn accepts(op: &str, field: &str) -> bool {
    entries::op::op_fields(op).is_some_and(|f| f.contains(&field))
}

/// Narrow the typed request to the ledger operation's accepted and
/// required fields, using the ledger's field contract.
pub(crate) fn mcp_request(name: &str, mut schema: Value) -> Value {
    let command = name.strip_prefix("entry.").expect("entry operation");
    let op = OP_COMMANDS
        .iter()
        .find_map(|(cmd, op)| (*cmd == command).then_some(*op))
        .expect("one-op ledger command");
    let required = entries::op::op_required_fields(op).expect("ledger fields");
    let properties = schema["properties"]
        .as_object_mut()
        .expect("ledger request properties");
    let mut required_keys = vec!["node".to_owned()];
    properties.retain(|key, property| {
        let field = match key.as_str() {
            "entry" => entry_key(op),
            "ref" => "refs",
            "commit" => "commits",
            "path" => "paths",
            key => key,
        };
        if required.contains(&field) {
            required_keys.push(key.clone());
            let property = property.as_object_mut().expect("required field schema");
            property.insert("type".into(), json!("string"));
            property.remove("default");
        }
        key == "node" || accepts(op, field)
    });
    assert_eq!(required_keys.len(), required.len() + 1);
    schema["required"] = json!(required_keys);
    if op == "attest" {
        // The parser attests an existing entry or records a new finding.
        // A new finding needs at least one fix commit. A null optional
        // field is omitted from the ledger object.
        schema["properties"]["commit"]
            .as_object_mut()
            .expect("attestation commit schema")
            .remove("default");
        schema["oneOf"] = json!([
            {"required": ["entry"], "properties": {
                "entry": {"type": "string"}, "title": {"type": "null"},
                "text": {"type": "null"}, "severity": {"type": "null"},
                "anchor": {"type": "null"}
            }},
            {"required": ["title", "commit"], "properties": {
                "entry": {"type": "null"}, "title": {"type": "string"},
                "commit": {"minItems": 1}
            }}
        ]);
    }
    schema
}

/// The op object an op command stands for: only the fields given.
pub fn object_of(op: &str, a: &OpRequest) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("op".into(), op.into());
    let mut put = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.into(), v.clone().into());
        }
    };
    put(entry_key(op), &a.entry);
    put("kind", &a.kind);
    put("title", &a.title);
    put("text", &a.text);
    put("severity", &a.severity);
    put("anchor", &a.anchor);
    put("asked_of", &a.asked_of);
    put("slot", &a.slot);
    put("sha", &a.sha);
    put("repoint", &a.repoint);
    put("at", &a.at);
    put("of", &a.of);
    put("to", &a.to);
    put("state", &a.state);
    put("range", &a.range);
    put("verdict", &a.verdict);
    put("for", &a.for_person);
    put("ruling", &a.ruling);
    put("override", &a.override_of);
    let mut list = |k: &str, v: &[String]| {
        if !v.is_empty() {
            m.insert(k.into(), json!(v));
        }
    };
    list("requirement", &a.requirement);
    list("refs", &a.refs);
    list("supersedes", &a.supersedes);
    list("evidence", &a.evidence);
    list("commits", &a.commits);
    list("paths", &a.paths);
    list("confirm_fix_paths", &a.confirm_fix_paths);
    if a.blocking {
        m.insert("blocking".into(), true.into());
    }
    if a.supersede {
        m.insert("supersede".into(), true.into());
    }
    m
}

/// One op command: its op on the node, whose refusal is the command's.
fn one(call: &Call, op: &str, req: &OpRequest) -> Report<UpdateData> {
    let ran = apply(call, &req.node, vec![Ok(object_of(op, req))]).and_then(|r| {
        let notes = r.diagnostics;
        let Some(d) = r.data else {
            return Err(GraphError::failure(
                Code::EntryBadOp,
                "the op gave no result",
            ));
        };
        match d.results.into_iter().next() {
            Some(mut r) if !r.ok => {
                let full = r.refusal.take();
                Err(published(full, &r))
            }
            r => Ok(with_notes(
                UpdateData {
                    node: d.node,
                    results: r.into_iter().collect(),
                },
                notes,
            )),
        }
    });
    report(ran)
}

/// A refused op's diagnostic as the caller sees it: in full, unless any
/// of it (message, hint, path, facts) looks like it holds a credential,
/// as a value the caller passed may (a credential given as `at` is quoted
/// by the unknown-commit refusal). Then only its code goes out.
fn published(refusal: Option<GraphError>, r: &OpResult) -> GraphError {
    refusal
        .filter(|e| {
            let d = &e.diagnostic;
            let texts = [Some(d.message.as_str()), d.hint.as_deref()];
            // The text fields as written, then every field (facts and
            // locations included) as one debug rendering.
            !texts
                .into_iter()
                .flatten()
                .any(crate::credentials::looks_secret)
                && !crate::credentials::looks_secret(&format!("{d:?}"))
        })
        .unwrap_or_else(|| single_refusal(r))
}

fn single_refusal(r: &OpResult) -> GraphError {
    let code = r
        .code
        .as_deref()
        .and_then(Code::parse)
        .unwrap_or(Code::EntryBadOp);
    GraphError::conflict(code, format!("refused: {}", code.as_str()))
}

/// The op commands, each its op on the node named: `entry add` makes an
/// `add`, `entry complete` a `review.complete`, and so on.
macro_rules! op_commands {
    ($($name:ident $command:literal => $op:literal),* $(,)?) => {
        $(
            #[doc = concat!("`entry ", $command, "`: one `", $op, "` op.")]
            pub(crate) fn $name(call: &Call, req: &OpRequest) -> Report<UpdateData> {
                one(call, $op, req)
            }
        )*
        /// Each op command's name under `entry`, with its op.
        pub const OP_COMMANDS: &[(&str, &str)] = &[$(($command, $op)),*];
    };
}

op_commands! {
    add "add" => "add",
    ask "ask" => "ask",
    answer "answer" => "answer",
    decide "decide" => "decide",
    propose "propose" => "propose",
    complete "complete" => "review.complete",
    finding "finding" => "review.finding",
    fix "fix" => "fix",
    verify "verify" => "verify",
    attest "attest" => "attest",
    reopen "reopen" => "reopen",
    reject "reject" => "reject",
    dispute "dispute" => "dispute",
    residual "residual" => "residual",
    duplicate "duplicate" => "duplicate",
    outdated "outdated" => "outdated",
    withdraw "withdraw" => "withdraw",
    close "close" => "close",
    confirm "confirm" => "confirm",
    resolve "resolve" => "resolve",
    r#move "move" => "move",
    req "req" => "req",
}
