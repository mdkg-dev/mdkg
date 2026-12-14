//! Committed agent definitions, separate from machine-local session state.

use std::path::Path;

use serde_json::{Value, json};

use crate::{policy::Policy, state};
use mdkg_session::orchestration::agent::{Definition, SCHEMA, bad, check_name, valid_follow};
use mdkg_session::{AgentHarness, RunError};

/// Validation shared by every execution path, including saved agents.
pub fn check_execution(config: &Value, name: &str) -> Result<(), RunError> {
    wake_kinds(config, name)?;
    let entry = config.get("agents").and_then(|a| a.get(name));
    if entry
        .and_then(|a| a.get("follow"))
        .is_some_and(|v| !valid_follow(v))
    {
        return Err(bad(format!("agent {name}: follow must be notes or merge")));
    }
    if entry
        .and_then(|a| a.get("extends"))
        .is_some_and(|v| !v.is_null())
    {
        return Err(bad(format!(
            "agent {name}: extends is reserved; remote definitions are not implemented"
        )));
    }
    if entry
        .and_then(|a| a.get("mode"))
        .is_some_and(|v| v != "auto")
    {
        return Err(bad(format!(
            "agent {name}: mode must be auto; other presets are reserved for a later release"
        )));
    }
    for field in ["sandbox", "approvals"] {
        if entry
            .and_then(|a| a.get(field))
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            return Err(bad(format!("agent {name}: {field} must be a string")));
        }
    }
    Ok(())
}

/// Read the optional wake filter without changing omitted and empty into the
/// same setting. Shared by supervisor and interactive mail consumers.
pub fn wake_kinds(config: &Value, name: &str) -> Result<Option<Vec<String>>, RunError> {
    let Some(value) = config
        .get("agents")
        .and_then(|agents| agents.get(name))
        .and_then(|agent| agent.get("wake_kinds"))
    else {
        return Ok(None);
    };
    let kinds: Option<Vec<String>> = serde_json::from_value(value.clone())
        .map_err(|_| bad(format!("agent {name}: wake_kinds must list mail kinds")))?;
    check_wake_kinds(name, kinds.as_deref())?;
    Ok(kinds)
}

fn check_wake_kinds(name: &str, kinds: Option<&[String]>) -> Result<(), RunError> {
    for kind in kinds.into_iter().flatten() {
        if !mdkg_session::mail::KINDS.contains(&kind.as_str()) {
            return Err(bad(format!("agent {name}: unknown wake kind {kind:?}")));
        }
    }
    Ok(())
}

/// An agent definition parsed as this launcher runs it: the record's
/// fields ([`Definition`], mdkg-session's) and every execution rule.
pub fn parse(name: &str, value: Value) -> Result<Definition, RunError> {
    check_name(name)?;
    if value.get("follow").is_some_and(|v| !valid_follow(v)) {
        return Err(bad(format!("agent {name}: follow must be notes or merge")));
    }
    let definition: Definition =
        serde_json::from_value(value).map_err(|e| bad(format!("agent {name}: {e}")))?;
    if definition.schema != SCHEMA {
        return Err(bad(format!("agent {name}: schema must be {SCHEMA}")));
    }
    if definition.mode != "auto" {
        return Err(bad(format!(
            "agent {name}: mode must be auto; other presets are reserved for a later release"
        )));
    }
    if definition.extends.as_ref().is_some_and(|s| s.is_empty()) {
        return Err(bad(format!("agent {name}: extends must not be empty")));
    }
    if definition
        .goal
        .as_ref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err(bad(format!("agent {name}: goal must name a goal node")));
    }
    if definition.extends.is_none() && (definition.harness.is_none() || definition.role.is_none()) {
        return Err(bad(format!("agent {name}: harness and role are required")));
    }
    if definition.cwd.is_some() && definition.worktree == Some(true) {
        return Err(bad(format!("agent {name}: use cwd or worktree, not both")));
    }
    // A hosted harness (its host launches it, never this launcher) has no
    // adapter here: its effort is checked as a remote definition's is, and
    // its native sandbox and approvals values are its host's to check.
    let launched = definition.harness.and_then(AgentHarness::launched);
    state::check_configured_effort(launched, definition.effort.as_deref()).map_err(
        |mut error| {
            error.message = format!("agent {name}: {}", error.message);
            error
        },
    )?;
    mdkg_session::state::check_reports_to(name, &definition.reports_to)?;
    check_wake_kinds(name, definition.wake_kinds.as_deref())?;
    if let (Some(_), Some(role)) = (definition.harness, definition.role) {
        state::check_native(
            launched,
            role,
            &definition.mode,
            definition.sandbox.as_deref(),
            definition.approvals.as_deref(),
        )?;
    }
    Policy::for_agent(&json!({"agents": {name: &definition}}), name)?;
    Ok(definition)
}

/// The launcher's check of an agent definition, as the kernel's
/// `agents add` and `edit` take it (`mdkg_api::Options::launcher_definition`):
/// the whole definition parsed as this launcher runs it, and given back as
/// it writes it, its defaults filled in.
pub fn launcher_check(name: &str, value: Value) -> Result<Value, mdkg_graph::GraphError> {
    let definition = parse(name, value).map_err(RunError::into_graph_error)?;
    serde_json::to_value(definition).map_err(|e| bad(e.to_string()).into_graph_error())
}

/// Replace the value with one committed authority, including file-backed
/// definitions over legacy inline entries.
pub fn merge(root: &Path, config: &mut Value) -> Result<(), RunError> {
    *config = authority_config(&super::authority(root)?)?;
    Ok(())
}

/// Validate the surviving committed definitions before optional layers can
/// hide an invalid entry. File definitions replace inline entries whole.
pub fn validate_authority(authority: &mdkg_graph::graphref::Authority) -> Result<(), RunError> {
    for (name, entry) in &authority.definitions {
        if entry.inline {
            check_inline(name, &entry.value)?;
        } else {
            parse(name, entry.value.clone())?;
        }
    }
    Ok(())
}

/// A legacy inline `agents.<name>` entry of the committed config, checked
/// as this launcher runs one: its name, `cwd` or `worktree`, and its
/// execution rules ([`check_execution`]).
fn check_inline(name: &str, entry: &Value) -> Result<(), RunError> {
    check_name(name)?;
    let fields = entry
        .as_object()
        .ok_or_else(|| bad(format!("agent {name}: definition must be an object")))?;
    let cwd = match fields.get("cwd") {
        None | Some(Value::Null) => false,
        Some(Value::String(_)) => true,
        Some(_) => return Err(bad(format!("agent {name}: cwd must be a string"))),
    };
    let worktree = match fields.get("worktree") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(bad(format!("agent {name}: worktree must be a boolean"))),
    };
    if cwd && worktree {
        return Err(bad(format!("agent {name}: use cwd or worktree, not both")));
    }
    check_execution(&json!({"agents": {name: entry}}), name)
}

/// The launcher's read of one committed definition, as the kernel's
/// fail-closed readers take it (`mdkg_api::Options::launcher_read`): a
/// definition file's whole definition ([`parse`]), or a legacy
/// inline entry (`inline`) by its execution rules, refused when it's
/// invalid; and the goal node it names, if any. A definition naming a
/// hosted harness (agy) reads as valid here: only launching it is
/// refused ([`crate::watch::hosted`]).
pub fn launcher_read(
    name: &str,
    value: &Value,
    inline: bool,
) -> Result<Option<String>, mdkg_graph::GraphError> {
    committed_read(name, value, inline).map_err(RunError::into_graph_error)
}

fn committed_read(name: &str, value: &Value, inline: bool) -> Result<Option<String>, RunError> {
    if !inline {
        return Ok(parse(name, value.clone())?.goal);
    }
    check_inline(name, value)?;
    match value.get("goal") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(goal)) if !goal.trim().is_empty() => Ok(Some(goal.clone())),
        Some(_) => Err(bad(format!("agent {name}: goal must name a goal node"))),
    }
}

/// Materialize the authored agent map from one pinned graph snapshot.
/// File definitions replace legacy inline entries whole, just as in
/// management reads; inline entries retain their authored values.
pub fn authority_config(authority: &mdkg_graph::graphref::Authority) -> Result<Value, RunError> {
    validate_authority(authority)?;
    let mut config = authority.config.clone();
    if !config.is_object() {
        return Err(bad("agent configuration must be an object"));
    }
    for (name, entry) in &authority.definitions {
        if entry.inline {
            continue;
        }
        let definition = parse(name, entry.value.clone())?;
        let object = config
            .as_object_mut()
            .ok_or_else(|| bad("agent configuration must be an object"))?;
        let agents = object.entry("agents").or_insert_with(|| json!({}));
        if agents.is_null() {
            *agents = json!({});
        }
        agents
            .as_object_mut()
            .ok_or_else(|| bad("agents must be an object"))?
            .insert(
                name.clone(),
                serde_json::to_value(definition).map_err(|e| bad(e.to_string()))?,
            );
    }
    Ok(config)
}

/// The `protect` list the graph authority gives `actor`, read from the
/// graph ref in ref mode, never from a checkout's definition file.
/// A positively absent checkout graph defines nobody, so it protects
/// nothing extra; any other failure is an error, which a caller refuses on.
pub fn committed_protect(root: &Path, actor: &str) -> Result<Vec<String>, RunError> {
    let Some(authority) = mdkg_session::orchestration::authority_or_absent(root)? else {
        return Ok(Vec::new());
    };
    let config = authority_config(&authority)?;
    match config
        .get("agents")
        .and_then(|agents| agents.get(actor))
        .and_then(|agent| agent.get("protect"))
    {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| {
                name.as_str()
                    .map(String::from)
                    .ok_or_else(|| bad("an agent's protect list must hold branch names"))
            })
            .collect(),
        Some(_) => Err(bad("an agent's protect list must be an array")),
    }
}

/// The actor's wake kinds from the pinned graph authority. An absent graph
/// has no filter; unreadable or invalid authority is an error.
pub fn committed_wake_kinds(root: &Path, actor: &str) -> Result<Option<Vec<String>>, RunError> {
    let Some(authority) = mdkg_session::orchestration::authority_or_absent(root)? else {
        return Ok(None);
    };
    wake_kinds(&authority_config(&authority)?, actor)
}

#[cfg(test)]
mod receipt_target_tests {
    use super::*;
    use mdkg_session::{Harness, Role};

    #[test]
    fn committed_inline_definitions_are_validated_before_use() {
        use mdkg_graph::graphref::{Authority, Def};

        for harness in ["claude", "codex", "opencode"] {
            let value = json!({"harness": harness, "role": "worker"});
            let mut authority = Authority {
                source: "graph:fixture".into(),
                graph_ref: Some("refs/heads/mdkg-graph".into()),
                commit: "fixture".into(),
                graph_id: "fixture".into(),
                config: json!({"agents": {"worker": value}}),
                definitions: std::collections::BTreeMap::from([(
                    "worker".into(),
                    Def {
                        blob: "fixture".into(),
                        value: value.clone(),
                        inline: true,
                    },
                )]),
                agents: Box::default(),
            };
            validate_authority(&authority).unwrap();
            for (field, invalid) in [
                ("cwd", json!(42)),
                ("worktree", json!("yes")),
                ("follow", json!("always")),
                ("extends", json!("elsewhere")),
                ("mode", json!("manual")),
                ("sandbox", json!(false)),
                ("approvals", json!([])),
            ] {
                let mut invalid_value = value.clone();
                invalid_value[field] = invalid;
                authority.config["agents"]["worker"] = invalid_value.clone();
                authority.definitions.get_mut("worker").unwrap().value = invalid_value;
                assert!(validate_authority(&authority).is_err(), "{harness} {field}");
            }
            let both = json!({"cwd":"/worker", "worktree":true});
            authority.config["agents"]["worker"] = both.clone();
            authority.definitions.get_mut("worker").unwrap().value = both;
            assert!(
                validate_authority(&authority).is_err(),
                "{harness} locations"
            );

            // A file replaces the invalid inline entry rather than layering
            // it; only the surviving definition may govern the actor.
            authority.definitions.insert(
                "worker".into(),
                Def {
                    blob: "file".into(),
                    value: json!({"schema":SCHEMA,"harness":harness,"role":"worker"}),
                    inline: false,
                },
            );
            let resolved = authority_config(&authority).unwrap();
            assert_eq!(resolved["agents"]["worker"]["harness"], harness);
            assert!(resolved["agents"]["worker"].get("cwd").is_none());
        }
    }

    #[test]
    fn wake_kinds_preserve_omitted_empty_and_explicit_filters_for_every_harness() {
        for harness in ["claude", "codex", "opencode"] {
            let base = json!({"schema":SCHEMA,"harness":harness,"role":"worker"});
            let definition = parse("worker", base.clone()).unwrap();
            assert!(definition.wake_kinds.is_none());
            assert!(
                serde_json::to_value(definition)
                    .unwrap()
                    .get("wake_kinds")
                    .is_none()
            );
            for kinds in [json!([]), json!(["question", "decision", "handoff"])] {
                let mut value = base.clone();
                value["wake_kinds"] = kinds.clone();
                let definition = parse("worker", value.clone()).unwrap();
                assert_eq!(
                    serde_json::to_value(&definition).unwrap()["wake_kinds"],
                    kinds
                );
                let config = json!({"agents":{"worker":value}});
                assert_eq!(
                    wake_kinds(&config, "worker").unwrap(),
                    definition.wake_kinds
                );
                check_execution(&config, "worker").unwrap();
            }
            for invalid in [
                json!("question"),
                json!([1]),
                json!(["unknown"]),
                json!([""]),
            ] {
                let mut value = base.clone();
                value["wake_kinds"] = invalid;
                assert!(parse("worker", value.clone()).is_err());
                assert!(check_execution(&json!({"agents":{"worker":value}}), "worker").is_err());
            }
            assert_eq!(
                wake_kinds(&json!({"agents":{"worker":base}}), "worker").unwrap(),
                None
            );
        }
    }

    #[test]
    fn a_goal_names_one_lanes_goal_for_each_harness() {
        for harness in ["claude", "codex", "opencode"] {
            let value = json!({"schema": SCHEMA, "harness": harness, "role": "worker"});
            assert!(parse("worker", value.clone()).unwrap().goal.is_none());
            let mut named = value.clone();
            named["goal"] = "goal-2".into();
            let parsed = parse("worker", named).unwrap();
            assert_eq!(parsed.goal.as_deref(), Some("goal-2"));
            assert_eq!(serde_json::to_value(&parsed).unwrap()["goal"], "goal-2");
            for bad in [json!(""), json!("  "), json!(7)] {
                let mut invalid = value.clone();
                invalid["goal"] = bad;
                assert!(parse("worker", invalid).is_err());
            }
        }
        // The launcher's read gives the goal a definition names: a file's,
        // or a legacy inline entry's, which must name a goal node too.
        let file =
            json!({"schema": SCHEMA, "harness": "codex", "role": "worker", "goal": "goal-2"});
        assert_eq!(
            launcher_read("a", &file, false).unwrap().as_deref(),
            Some("goal-2")
        );
        assert_eq!(
            launcher_read("a", &file, true).unwrap().as_deref(),
            Some("goal-2")
        );
        for none in [json!({"role": "worker"}), json!({"goal": null})] {
            assert_eq!(launcher_read("b", &none, true).unwrap(), None, "{none}");
        }
        for bad in [json!({"goal": ""}), json!({"goal": ["goal-2"]})] {
            assert!(launcher_read("c", &bad, true).is_err(), "{bad}");
        }
        // A file must be a whole definition; an inline entry the launcher
        // can't run is refused like one in `validate_authority`.
        assert!(launcher_read("d", &json!({"goal": "goal-2"}), false).is_err());
        assert!(launcher_read("d", &json!({"mode": "fast"}), true).is_err());
        assert!(launcher_read("defaults", &json!({}), true).is_err());
    }

    #[test]
    fn follow_is_validated_for_each_harness() {
        for harness in ["claude", "codex", "opencode"] {
            let mut value = json!({"schema": SCHEMA, "harness": harness, "role": "worker"});
            assert!(parse("worker", value.clone()).unwrap().follow.is_none());
            for follow in ["notes", "merge"] {
                value["follow"] = json!(follow);
                assert_eq!(
                    parse("worker", value.clone()).unwrap().follow.as_deref(),
                    Some(follow)
                );
                assert!(check_execution(&json!({"agents":{"worker":value}}), "worker").is_ok());
            }
            for invalid in [json!("always"), Value::Null, json!(true)] {
                value["follow"] = invalid;
                assert!(parse("worker", value.clone()).is_err());
                assert!(check_execution(&json!({"agents":{"worker":value}}), "worker").is_err());
            }
        }
    }

    #[test]
    fn definitions_refuse_self_and_reserved_receipt_targets() {
        let value = json!({"schema": SCHEMA, "harness": "codex", "role": "worker"});
        assert_eq!(
            parse("worker", value.clone()).unwrap().reports_to,
            "orchestrator"
        );
        assert!(
            parse("orchestrator", value.clone()).is_err(),
            "the omitted default must not report to itself"
        );
        for target in ["worker", "mdkg:receipts", "mdkg:other", "MDKG:receipts"] {
            let mut invalid = value.clone();
            invalid["reports_to"] = target.into();
            assert!(parse("worker", invalid).is_err(), "{target}");
        }
        for name in ["mdkg:receipts", "MDKG:other"] {
            assert!(parse(name, value.clone()).is_err());
        }
        let mut fixed = value;
        fixed["reports_to"] = "lead".into();
        assert_eq!(parse("orchestrator", fixed).unwrap().reports_to, "lead");
    }

    #[test]
    fn stale_inline_receipt_targets_do_not_override_saved_state() {
        let saved = state::resolve(
            "worker",
            None,
            state::SpecFlags {
                harness: Some(Harness::Codex),
                role: Some(Role::Worker),
                reports_to: Some("lead".into()),
                ..Default::default()
            },
            Path::new("/repo/worker"),
        )
        .unwrap();
        for target in [json!("worker"), json!("mdkg:receipts"), Value::Null] {
            let config = json!({"agents": {"worker": {"reports_to": target}}});
            // Legacy inline entries initialize new agents only. Execution
            // validates the resolved spec, not these possibly stale fields.
            check_execution(&config, "worker").unwrap();
            let resolved = state::resolve(
                "worker",
                Some(saved.clone()),
                state::SpecFlags::default(),
                Path::new("/repo/worker"),
            )
            .unwrap();
            assert_eq!(resolved.spec.reports_to, "lead");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_format::settings::{Environment, Input, Layer, Origin};
    use mdkg_graph::config::layers::Project;
    use mdkg_session::orchestration::agent::{authority_layer_inputs, resolve_layers};
    use std::fs;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("mdkg-agent-layers-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&root).unwrap();
            let fixture = Self(fs::canonicalize(root).unwrap());
            crate::test_git::init_without_identity(
                &fixture.0.join("project"),
                "main",
                &["--template="],
            );
            fixture
        }
        fn git(&self, args: &[&str]) -> Vec<u8> {
            let output = std::process::Command::new("git")
                .current_dir(self.0.join("project"))
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &self.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "init.templateDir=",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }
        fn commit_graph(&self) {
            self.git(&["add", "--", ".mdkg"]);
            self.git(&["commit", "-q", "-m", "fixture graph"]);
        }
        fn write(&self, path: &str, bytes: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// Nothing one process keeps between authority reads (its repositories,
    /// their delta-base cache) serves an older graph commit: each read sees
    /// the newest, in either mode, when the definitions are packed as
    /// deltas, when a repack replaces the pack the last read used, and when
    /// the new commit is loose on top of a pack.
    #[test]
    fn one_process_reads_each_new_graph_commit_from_packed_deltas() {
        let graph_id = "0192f3a0-0000-7000-8000-000000000000";
        let shared: String = (0..300)
            .map(|n| format!("Step {n}: the body every definition shares.\n"))
            .collect();
        for ref_mode in [false, true] {
            let f = Fixture::new();
            f.write(
                "project/.mdkg/config.json",
                &json!({"schema_version":3,"format_version":"0.7","graph_id":graph_id}).to_string(),
            );
            let root = f.0.join("project");
            let commit = |model: &str, repack: bool| {
                for i in 0..20 {
                    let instructions =
                        shared.replace(&format!("Step {i}:"), &format!("Step {i} ({model}):"));
                    f.write(
                        &format!("project/.mdkg/agents/lane-{i}.json"),
                        &json!({
                            "schema":SCHEMA, "harness":"codex", "role":"worker",
                            "model":model, "instructions":instructions
                        })
                        .to_string(),
                    );
                }
                f.commit_graph();
                if ref_mode {
                    f.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
                }
                if repack {
                    f.git(&["repack", "-a", "-d", "-f", "-q"]);
                    let pack = fs::read_dir(root.join(".git/objects/pack"))
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .find(|p| p.extension().is_some_and(|x| x == "idx"))
                        .unwrap();
                    let listed = f.git(&["verify-pack", "-v", pack.to_str().unwrap()]);
                    assert!(
                        String::from_utf8_lossy(&listed).contains("chain length = "),
                        "the fixture packs no delta"
                    );
                }
            };
            commit("first", true);
            if ref_mode {
                f.git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
                f.git(&[
                    "config",
                    &format!("mdkg.graph.{graph_id}.ref"),
                    "refs/heads/mdkg-graph",
                ]);
            }
            let read = |model: &str| {
                let authority = mdkg_session::orchestration::authority(&root).unwrap();
                for i in 0..20 {
                    let value = &authority.definitions[&format!("lane-{i}")].value;
                    assert_eq!(value["model"], model, "ref mode {ref_mode}, lane-{i}");
                    assert!(
                        value["instructions"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("Step {i} ({model}):")),
                        "ref mode {ref_mode}, lane-{i}"
                    );
                }
                authority.commit
            };
            let first = read("first");
            // The repack writes a new pack and deletes the one just read.
            commit("second", true);
            let second = read("second");
            commit("third", false);
            let third = read("third");
            assert!(first != second && second != third, "ref mode {ref_mode}");
        }
    }

    /// git.protect's list comes from the graph ref, whatever the agent's
    /// checkout file says or whether it's there.
    #[test]
    fn the_protect_list_is_read_from_the_graph_ref_not_the_checkout_file() {
        let f = Fixture::new();
        let graph_id = "0192f3a0-0000-7000-8000-000000000000";
        f.write(
            "project/.mdkg/config.json",
            &json!({"schema_version":3,"format_version":"0.7","graph_id":graph_id}).to_string(),
        );
        let file = f.write(
            "project/.mdkg/agents/lane-a.json",
            &json!({"schema":SCHEMA,"harness":"codex","role":"worker","protect":["release"]})
                .to_string(),
        );
        f.commit_graph();
        f.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
        f.git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        f.git(&[
            "config",
            &format!("mdkg.graph.{graph_id}.ref"),
            "refs/heads/mdkg-graph",
        ]);
        let root = f.0.join("project");
        assert_eq!(committed_protect(&root, "lane-a").unwrap(), ["release"]);
        // The agent empties its own uncommitted file, then deletes it.
        fs::write(
            &file,
            json!({"schema":SCHEMA,"harness":"codex","role":"worker"}).to_string(),
        )
        .unwrap();
        assert_eq!(committed_protect(&root, "lane-a").unwrap(), ["release"]);
        fs::remove_file(&file).unwrap();
        assert_eq!(committed_protect(&root, "lane-a").unwrap(), ["release"]);
        assert!(committed_protect(&root, "nobody").unwrap().is_empty());
        // An unreadable graph ref is an error, never an empty list.
        f.git(&["update-ref", "-d", "refs/heads/mdkg-graph"]);
        assert!(committed_protect(&root, "lane-a").is_err());
    }

    #[test]
    fn a_worker_writable_layer_cannot_change_an_agents_environment() {
        let fixture = Fixture::new();
        fixture.write(
            "project/.mdkg/config.json",
            &json!({
                "schema_version":3, "format_version":"0.7",
                "graph_id":"0192f3a0-0000-7000-8000-000000000000",
                "agents":{"worker":{"role":"worker","policy":{"env":{"allow":["CARGO_HOME"]}}}}
            })
            .to_string(),
        );
        let local = fixture.write("project/.git/mdkg/config.local.json", "{}");
        let root = fixture.0.join("project");
        let home = fixture.0.join("home");
        fixture.commit_graph();
        let authority = mdkg_session::orchestration::authority(&root).unwrap();
        let project = Project::from_authority(
            &authority,
            &root,
            Environment {
                home: Some(&home),
                ..Default::default()
            },
        )
        .unwrap();
        let refused = |patch: Value, what: &str| {
            fs::write(&local, patch.to_string()).unwrap();
            let e = resolve_layers(&project, &[], None, None).unwrap_err();
            assert!(
                e.to_string()
                    .contains(&format!("Local layer changes committed {what}")),
                "{e}"
            );
            assert_eq!(e.diagnostic.code.as_str(), "run.authority_override");
        };
        // Widening, opting out, narrowing, or replacing the whole policy.
        refused(
            json!({"agents":{"worker":{"policy":{"env":{"allow":["CARGO_HOME","GITHUB_TOKEN"]}}}}}),
            "policy.env",
        );
        refused(
            json!({"agents":{"worker":{"policy":{"env":{"inherit":true}}}}}),
            "policy.env",
        );
        refused(
            json!({"agents":{"worker":{"policy":{"env":null}}}}),
            "policy.env",
        );
        refused(json!({"agents":{"worker":{"policy":null}}}), "policy.env");
        refused(
            json!({"agents":{"defaults":{"env":{"inherit":true}}}}),
            "defaults.env",
        );
        // Other policy fields still apply from the local layer.
        fs::write(
            &local,
            json!({"agents":{"worker":{"policy":{"env":{"allow":["CARGO_HOME"]},"timeout":900}}}})
                .to_string(),
        )
        .unwrap();
        let resolved = resolve_layers(&project, &[], None, None).unwrap();
        assert_eq!(
            resolved.effective.values["agents"]["worker"]["policy"]["env"],
            json!({"allow":["CARGO_HOME"]})
        );
    }

    #[test]
    fn each_optional_authority_override_is_refused_before_layer_merging() {
        let fixture = Fixture::new();
        fixture.write(
            "project/.mdkg/config.json",
            &json!({
                "schema_version":3, "format_version":"0.7",
                "graph_id":"0192f3a0-0000-7000-8000-000000000000",
                "agents":{"worker":{"role":"worker","model":"project"}}
            })
            .to_string(),
        );
        let user = fixture.write(
            "home/.config/mdkg/config.json",
            &json!({"agents":{"worker":{"role":"reviewer"}}}).to_string(),
        );
        let local = fixture.write(
            "project/.git/mdkg/config.local.json",
            &json!({"agents":{"worker":{"role":"worker"}}}).to_string(),
        );
        let root = fixture.0.join("project");
        let home = fixture.0.join("home");
        fixture.commit_graph();
        let authority = mdkg_session::orchestration::authority(&root).unwrap();
        let project = Project::from_authority(
            &authority,
            &root,
            Environment {
                home: Some(&home),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            resolve_layers(&project, &[], None, None)
                .unwrap_err()
                .to_string()
                .contains("User layer changes committed role")
        );
        fs::write(
            user,
            json!({"agents":{"worker":{"model":"user"}}}).to_string(),
        )
        .unwrap();
        fs::write(
            &local,
            json!({"agents":{"worker":{"role":"reviewer"}}}).to_string(),
        )
        .unwrap();
        assert!(
            resolve_layers(&project, &[], None, None)
                .unwrap_err()
                .to_string()
                .contains("Local layer changes committed role")
        );
        fs::write(
            local,
            json!({"agents":{"worker":{"model":"local"}}}).to_string(),
        )
        .unwrap();
        let resolved = resolve_layers(&project, &[], None, None).unwrap();
        assert_eq!(
            resolved.effective.values["agents"]["worker"]["model"],
            "local"
        );
    }

    #[test]
    fn captured_agent_layers_replace_inline_and_preview_each_scope_without_authored_changes() {
        let fixture = Fixture::new();
        let project_value = json!({
            "schema_version":3, "format_version":"0.7",
            "graph_id":"0192f3a0-0000-7000-8000-000000000000",
            "agents":{
                "astra":{"harness":"codex","role":"worker","model":"inline","effort":"ultra",
                    "policy":{"inline_only":true}},
                "keep":{"model":"kept"}, "defaults":{"turn":{"max_turns":3}}
            }
        });
        let project_path = fixture.write("project/.mdkg/config.json", &project_value.to_string());
        let user_path = fixture.write(
            "home/.config/mdkg/config.json",
            &json!({
                "agents":{"astra":{"model":"user-model","instructions":"user instructions"}}
            })
            .to_string(),
        );
        let local_path = fixture.write(
            "project/.git/mdkg/config.local.json",
            &json!({
                "agents":{"astra":{"instructions":"local instructions"}}
            })
            .to_string(),
        );
        let file_path = fixture.write(
            "project/.mdkg/agents/astra.json",
            &json!({
                "schema":SCHEMA,"harness":"opencode","role":"worker"
            })
            .to_string(),
        );
        let root = fixture.0.join("project");
        let home = fixture.0.join("home");
        fixture.commit_graph();
        let authority = mdkg_session::orchestration::authority(&root).unwrap();
        let source = PathBuf::from(&authority.source);
        let project = Project::from_authority(
            &authority,
            &root,
            Environment {
                home: Some(&home),
                ..Environment::default()
            },
        )
        .unwrap();
        let definitions = authority_layer_inputs(&authority).unwrap();

        // Management still sees authored file values, never optional overrides.
        let authored = crate::orchestration::load_agent_config(&root).unwrap();
        assert!(authored["agents"]["astra"].get("model").is_none());
        assert!(authored["agents"]["astra"].get("instructions").is_none());
        assert!(authored["agents"]["astra"].get("effort").is_none());

        let before_project = fs::read(&project_path).unwrap();
        let before_file = fs::read(&file_path).unwrap();
        // Resolution must not recapture either project source.
        fs::write(&project_path, "changed project").unwrap();
        fs::write(&file_path, "changed definition").unwrap();
        let out = resolve_layers(&project, &definitions, None, None)
            .unwrap()
            .effective;
        assert_eq!(
            out.values["agents"]["astra"],
            json!({
                "schema":SCHEMA,"harness":"opencode","role":"worker",
                "model":"user-model","instructions":"local instructions"
            })
        );
        assert_eq!(out.values["agents"]["keep"]["model"], "kept");
        assert_eq!(out.values["agents"]["defaults"]["turn"]["max_turns"], 3);
        assert!(!out.origins.contains_key("/agents/astra/effort"));
        assert!(
            !out.origins
                .keys()
                .any(|key| key.starts_with("/agents/astra/policy"))
        );
        assert_eq!(
            out.origins["/agents/astra/harness"].path.as_ref(),
            Some(&source)
        );
        assert_eq!(
            out.origins["/agents/astra/model"].path.as_ref(),
            Some(&user_path)
        );
        assert_eq!(
            out.origins["/agents/astra/instructions"].path.as_ref(),
            Some(&local_path)
        );
        for (layer, path, model) in [
            (Layer::User, &user_path, "candidate-user"),
            (Layer::Local, &local_path, "candidate-local"),
            (Layer::Project, &source, "user-model"),
        ] {
            let value = if layer == Layer::Project {
                let mut value = project_value.clone();
                value["agents"]["astra"]["model"] = json!("ignored-inline-candidate");
                value["agents"]["keep"]["model"] = json!("candidate-project");
                value
            } else {
                json!({"agents":{"astra":{"model":model}}})
            };
            let candidate = Input::new(Origin::file(layer, path), value).unwrap();
            let out = resolve_layers(&project, &definitions, Some(&candidate), None)
                .unwrap()
                .effective;
            assert_eq!(out.values["agents"]["astra"]["model"], model);
            assert!(out.values["agents"]["astra"].get("effort").is_none());
            if layer == Layer::Project {
                assert_eq!(out.values["agents"]["keep"]["model"], "candidate-project");
            } else {
                assert_eq!(out.origins["/agents/astra/model"].layer, layer);
            }
        }
        let flags = json!({"agents":{"astra":{"model":"flag"}}});
        let out = resolve_layers(&project, &definitions, None, Some(&flags))
            .unwrap()
            .effective;
        assert_eq!(out.values["agents"]["astra"]["model"], "flag");
        assert_eq!(out.origins["/agents/astra/model"].layer, Layer::Flags);
        assert_eq!(project.project_input().value, project_value);
        assert_eq!(fs::read(&project_path).unwrap(), b"changed project");
        assert_eq!(fs::read(&file_path).unwrap(), b"changed definition");
        fs::write(&project_path, before_project).unwrap();
        fs::write(&file_path, before_file).unwrap();
    }

    #[test]
    fn definition_effort_uses_its_harness_and_remote_resolution_stays_reserved() {
        for harness in ["claude", "codex", "opencode"] {
            let definition = json!({
                "schema": SCHEMA, "harness": harness, "role": "worker", "effort": "ultra"
            });
            assert_eq!(parse("astra", definition).is_ok(), harness == "codex");
        }
        let remote = json!({"schema": SCHEMA, "extends": "reserved", "effort": "ultra"});
        assert!(parse("astra", remote.clone()).is_ok());
        assert!(check_execution(&json!({"agents": {"astra": remote}}), "astra").is_err());
        assert!(
            parse(
                "astra",
                json!({
                    "schema": SCHEMA, "extends": "reserved", "effort": "unknown"
                })
            )
            .is_err()
        );
        assert!(
            parse(
                "astra",
                json!({
                    "schema": SCHEMA, "role": "worker", "effort": "ultra"
                })
            )
            .is_err()
        );
    }

    /// A host's shipped reviewer template for agy, which that host launches.
    fn reviewer_agy() -> Value {
        json!({
            "schema": SCHEMA, "harness": "agy", "role": "reviewer",
            "model": "gemini-4-neon-high", "effort": "high",
            "instructions": "Reviewer in this room.",
            "reports_to": "orchestrator", "mode": "auto"
        })
    }

    #[test]
    fn an_agy_definition_parses_and_round_trips_as_written() {
        let template = reviewer_agy();
        let parsed = parse("r-neon-1", template.clone()).expect("agy reviewer");
        assert_eq!(
            parsed.harness,
            Some(AgentHarness::Hosted(mdkg_session::HostedHarness::Agy))
        );
        assert_eq!(parsed.harness.and_then(AgentHarness::launched), None);
        assert_eq!(
            launcher_check("r-neon-1", template.clone()).unwrap(),
            template
        );
        assert_eq!(launcher_read("r-neon-1", &template, false).unwrap(), None);
        let mut worker = template.clone();
        worker["role"] = json!("worker");
        worker["worktree"] = json!(true);
        worker["sandbox"] = json!("its-hosts-own-value");
        assert_eq!(launcher_check("w-neon-1", worker.clone()).unwrap(), worker);
        // Shared rules still hold: a read-only reviewer, a known effort,
        // the auto preset.
        for (field, value) in [
            ("sandbox", json!("workspace-write")),
            ("approvals", json!("never")),
            ("effort", json!("unknown")),
            ("mode", json!("fast")),
        ] {
            let mut bad = template.clone();
            bad[field] = value;
            assert!(parse("r-neon-1", bad).is_err(), "{field}");
        }
    }

    /// A build that predates a harness reads a definition naming it as an
    /// unknown variant of its harness type: a typed usage error naming the
    /// harness, never a panic. This build refuses one it doesn't know the
    /// same way, and the launcher's own `Harness` (the type the definition
    /// field had before agy) still refuses agy by that path.
    #[test]
    fn a_harness_this_build_doesnt_know_is_a_typed_refusal_naming_it() {
        let mut unknown = reviewer_agy();
        unknown["harness"] = json!("neon-next");
        let e = parse("r-neon-1", unknown.clone()).expect_err("unknown harness");
        assert_eq!(e.code, "usage.invalid_arguments");
        assert!(e.message.starts_with("agent r-neon-1: "), "{}", e.message);
        assert!(
            e.message.contains("unknown variant `neon-next`"),
            "{}",
            e.message
        );
        for known in ["`claude`", "`codex`", "`opencode`", "`agy`"] {
            assert!(e.message.contains(known), "{}", e.message);
        }
        let read = launcher_read("r-neon-1", &unknown, false).expect_err("read refuses");
        assert_eq!(read.diagnostic.code.as_str(), "usage.invalid_arguments");
        let check = launcher_check("r-neon-1", unknown).expect_err("check refuses");
        assert_eq!(check.diagnostic.code.as_str(), "usage.invalid_arguments");
        // The pre-agy field type, as an older build deserializes it.
        let old =
            serde_json::from_value::<mdkg_session::Harness>(json!("agy")).expect_err("old build");
        assert!(old.to_string().contains("unknown variant `agy`"), "{old}");
    }

    #[test]
    fn launched_harness_definitions_round_trip_unchanged() {
        for harness in mdkg_session::Harness::ALL {
            let definition = json!({
                "schema": SCHEMA, "harness": harness.as_str(), "role": "worker",
                "model": "m", "reports_to": "orchestrator", "mode": "auto"
            });
            let parsed = parse("lane", definition.clone()).expect("launched harness");
            assert_eq!(parsed.harness, Some(AgentHarness::Launched(harness)));
            assert_eq!(
                launcher_check("lane", definition.clone()).unwrap(),
                definition
            );
        }
    }
}
