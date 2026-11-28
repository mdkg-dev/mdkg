//! The kernel's side of committed agent definitions: the definition
//! schema's id, an agent's name, and the definitions as config layers (a
//! file's patch at project priority, and the optional layers checked
//! against the committed authority before they merge), and the file's
//! shape as the bundled launcher reads it ([`Definition`], whose schema is
//! `mdkg.agent.v1`). Parsing a whole definition as a launcher runs it is
//! the launcher's (`mdkg_run::orchestration::agent::parse`); the kernel's
//! record of one is `mdkg_api::agents::definition::Definition::split`.

use std::path::{Path, PathBuf};

use mdkg_format::settings::{self, Effective, Input, Layer, Origin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Harness, Role, RunError};

pub const SCHEMA: &str = "mdkg.agent.v1";

/// A definition the kernel or the launcher refuses, as a usage error:
/// the one constructor both use.
pub fn bad(message: impl Into<String>) -> RunError {
    RunError::usage("usage.invalid_arguments", message)
}

/// An agent's name: a mailbox name, never `defaults`.
pub fn check_name(name: &str) -> Result<(), RunError> {
    crate::state::check_name(name)?;
    if name == "defaults" {
        return Err(bad("defaults is reserved for the shared turn policy"));
    }
    Ok(())
}

fn reports_to_default() -> String {
    "orchestrator".into()
}

/// One `.mdkg/agents/<name>.json` file. The filename names the actor.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = definition_schema)]
pub struct Definition {
    #[schemars(schema_with = "schema_field")]
    pub schema: String,
    /// Reserved for remote definitions. Accepted and preserved, but not
    /// resolved by this release; a launcher refuses it explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "extends_field")]
    pub extends: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protect: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// How a worker follows the code base (mainRef). `notes`, the default:
    /// in ref mode (`mdkg.graph.ref` set) with a mainRef this clone holds,
    /// each turn `agents up` runs tells the worker how far its branch is
    /// behind, when it is; checkout mode, a level branch or a mainRef not
    /// here give no note. `merge` is accepted but acts as `notes` in this
    /// release: nothing is merged, and the note says to merge it yourself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "follow_field")]
    pub follow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<serde_json::Map<String, Value>>,
    /// The actor receiving deterministic turn receipts.
    #[serde(default = "reports_to_default")]
    pub reports_to: String,
    /// The goal node (any handle `show` resolves) this actor pursues: its
    /// `goal next` without an id takes this goal instead of the
    /// workspace's active one, and `goal current` lists it among the goals
    /// in progress with this actor beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "goal_field")]
    pub goal: Option<String>,
    /// Mail kinds that may start a turn. Omitted preserves the default wake
    /// rules; an empty list leaves mail for a manually started turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_kinds: Option<Vec<String>>,
    /// Cross-harness preset. This release supports auto only.
    #[serde(default = "mode_default")]
    #[schemars(schema_with = "mode_field")]
    pub mode: String,
    /// Override the preset with the harness's native sandbox value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Override the preset with the harness's native approval value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<String>,
}

fn mode_default() -> String {
    "auto".into()
}

fn mode_field(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "const": "auto" })
}

fn extends_field(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["string", "null"], "minLength": 1 })
}

fn goal_field(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "minLength": 1 })
}

fn follow_field(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "enum": ["notes", "merge"] })
}

/// Whether `value` is a `follow` this release takes: `notes` or `merge`.
pub fn valid_follow(value: &Value) -> bool {
    matches!(value.as_str(), Some("notes" | "merge"))
}

fn definition_schema(schema: &mut schemars::Schema) {
    schema.insert("anyOf".into(), json!([
        {"required": ["harness", "role"], "properties": {"harness": {"type":"string"}, "role": {"type":"string"}}},
        {"required": ["extends"], "properties": {"extends": {"type":"string", "minLength":1}}}
    ]));
}

fn schema_field(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "const": SCHEMA })
}

/// Definition patches at project priority. Operations that also need the
/// config should pin one authority and use [`authority_layer_inputs`].
pub fn layer_inputs(root: &Path) -> Result<Vec<Input>, RunError> {
    authority_layer_inputs(&super::authority(root)?)
}

/// File-backed definition patches from the same pinned authority as the
/// project configuration. Keep raw authored fields and their shared graph
/// origin; typed execution validation is performed by runtime consumers.
pub fn authority_layer_inputs(
    authority: &mdkg_graph::graphref::Authority,
) -> Result<Vec<Input>, RunError> {
    authority
        .definitions
        .iter()
        .filter(|(_, definition)| !definition.inline)
        .map(|(name, definition)| {
            check_name(name)?;
            Input::new(
                Origin::file(Layer::Project, &authority.source),
                json!({"agents": {name: definition.value}}),
            )
            .map_err(|e| bad(e.to_string()))
        })
        .collect()
}

/// Refuse changes to graph-owned authority in one optional layer or flags,
/// even if a later layer would mask them. Compare after applying each patch
/// to the authored snapshot so replacing an enclosing object cannot bypass
/// the check. Flags may still create an ad hoc agent absent from the graph.
pub fn check_authority_override(authored: &Value, optional: &Input) -> Result<(), RunError> {
    if !matches!(
        optional.origin.layer,
        Layer::User | Layer::Local | Layer::Flags
    ) {
        return Err(bad(
            "authority override check expects an optional layer or flags",
        ));
    }
    // A layer merges key by key, so one that sets neither `orchestration`
    // nor `agents` leaves every field compared below as it was: no need to
    // copy and layer the whole authored snapshot (all of it the agents'
    // definitions) to find that out. It's still checked as `apply` would.
    if let Some(patch) = optional.value.as_object()
        && !patch.contains_key("orchestration")
        && !patch.contains_key("agents")
    {
        Input::new(optional.origin.clone(), optional.value.clone())
            .map_err(|e| bad(e.to_string()))?;
        return Ok(());
    }
    let defaults = settings::defaults().map_err(|e| bad(e.to_string()))?;
    let project = Input::new(Origin::value(Layer::Project), authored.clone())
        .map_err(|e| bad(e.to_string()))?;
    let mut effective = Effective::new(&defaults).map_err(|e| bad(e.to_string()))?;
    effective.apply(&project).map_err(|e| bad(e.to_string()))?;
    let before = effective.values.clone();
    effective.apply(optional).map_err(|e| bad(e.to_string()))?;
    let after = &effective.values;
    let refused = |field: &str| {
        RunError::usage(
            "run.authority_override",
            format!(
                "the {:?} layer changes committed {field}",
                optional.origin.layer
            ),
        )
    };
    for field in ["branch", "worktree"] {
        if before.get("orchestration").and_then(|v| v.get(field))
            != after.get("orchestration").and_then(|v| v.get(field))
        {
            return Err(refused(field));
        }
    }
    // Optional-only entries are never admitted as agents. They are not
    // authority overrides of a graph-defined actor.
    let names = authored
        .get("agents")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|agents| agents.keys())
        .filter(|name| name.as_str() != "defaults");
    for name in names {
        for field in [
            "role",
            "reports_to",
            "wake_kinds",
            "protect",
            "placement",
            "follow",
            "cwd",
            "worktree",
            "base",
            // Lanes pull from their goal, read only from committed
            // definitions: a layer that changed it would show a goal
            // the actor never pulls from.
            "goal",
        ] {
            let get = |value: &Value| {
                value
                    .get("agents")
                    .and_then(|agents| agents.get(name))
                    .and_then(|agent| agent.get(field))
                    .cloned()
            };
            if get(&before) != get(after) {
                return Err(refused(field));
            }
        }
        // The environment its turns get: a worker can write the
        // machine-local layer, so it must not widen what its next
        // supervisor passes (#17692, orchestrator #17730).
        if env_of(&before, &[name.as_str(), "policy"]) != env_of(after, &[name.as_str(), "policy"])
        {
            return Err(refused("policy.env"));
        }
    }
    if env_of(&before, &["defaults"]) != env_of(after, &["defaults"]) {
        return Err(refused("defaults.env"));
    }
    Ok(())
}

/// `agents.<path…>.env` in `config`, if set.
fn env_of<'a>(config: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter()
        .try_fold(config.get("agents")?, |v, k| v.get(*k))?
        .get("env")
}

/// Resolve raw file definitions using the same whole-entry replacement as
/// authored management reads, within the project layer only. Lower user values
/// and higher machine-local/flag values retain their ordinary precedence.
/// `definitions` must be the captured result of [`layer_inputs`]; none of the
/// captured project or definition files are reread or changed here.
///
/// A scoped edit candidate is resolved at its actual layer. A project candidate
/// is transformed before merging, while a user/local candidate is passed beside
/// the transformed captured project. The graph resolver checks all identities
/// and source paths; typed execution validation belongs to the consumer.
pub fn resolve_layers(
    project: &mdkg_graph::config::layers::Project,
    definitions: &[Input],
    replacement: Option<&Input>,
    flags: Option<&Value>,
) -> Result<mdkg_graph::config::layers::Resolved, mdkg_graph::GraphError> {
    use mdkg_format::Code;
    use mdkg_graph::GraphError;

    let settings_error = |error: settings::Error| {
        let code = match error.kind {
            settings::ErrorKind::Invalid => Code::ConfigInvalid,
            settings::ErrorKind::Read | settings::ErrorKind::TooLarge => Code::ConfigUnreadable,
        };
        let mut result = GraphError::failure(code, error.to_string());
        result.diagnostic.path = error.origin.path.map(|p| p.to_string_lossy().into_owned());
        result
    };
    let mut input = replacement
        .filter(|candidate| candidate.origin.layer == Layer::Project)
        .unwrap_or_else(|| project.project_input())
        .clone();
    if let Some(agents) = input.value.get_mut("agents").and_then(Value::as_object_mut) {
        for definition in definitions {
            if let Some(entries) = definition.value.get("agents").and_then(Value::as_object) {
                for name in entries.keys() {
                    agents.remove(name);
                }
            }
        }
    }
    let defaults = settings::defaults().map_err(&settings_error)?;
    let authored = settings::Layers {
        user: None,
        project: Some(input.clone()),
        local: None,
    }
    .resolve(&defaults, definitions, None)
    .map_err(&settings_error)?;
    let mut replacements = vec![input];
    for (layer, path) in [
        (Layer::User, project.paths().user.as_deref()),
        (Layer::Local, project.paths().local.as_deref()),
    ] {
        let Some(path) = path else { continue };
        // Capture each optional source once. A missing source is represented
        // by an empty patch so the resolver cannot reread it later.
        let candidate = match replacement.filter(|r| r.origin.layer == layer) {
            Some(candidate) => candidate.clone(),
            None => match Input::read(layer, path).map_err(&settings_error)? {
                Some(candidate) => candidate,
                None => {
                    Input::new(Origin::file(layer, path), json!({})).map_err(&settings_error)?
                }
            },
        };
        check_authority_override(&authored.values, &candidate).map_err(|error| {
            GraphError::usage(
                Code::parse(&error.code).unwrap_or(Code::ConfigInvalid),
                error.message,
            )
        })?;
        replacements.push(candidate);
    }
    if let Some(flags) = flags {
        let flags =
            Input::new(Origin::value(Layer::Flags), flags.clone()).map_err(&settings_error)?;
        check_authority_override(&authored.values, &flags).map_err(|error| {
            GraphError::usage(
                Code::parse(&error.code).unwrap_or(Code::ConfigInvalid),
                error.message,
            )
        })?;
    }
    if let Some(replacement) = replacement.filter(|r| {
        !matches!(r.origin.layer, Layer::Project | Layer::User | Layer::Local)
            || (r.origin.layer == Layer::User && project.paths().user.is_none())
            || (r.origin.layer == Layer::Local && project.paths().local.is_none())
    }) {
        // Preserve the resolver's invalid-source refusal for other layers or
        // optional sources that discovery did not select.
        replacements.push(replacement.clone());
    }
    project.resolve_replacements(&replacements, definitions, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_layers_cannot_change_or_remove_authority_fields() {
        for harness in ["claude", "codex", "opencode"] {
            let authored = json!({
                "agents":{"worker":{
                    "harness":harness,"role":"worker","reports_to":"lead",
                    "protect":["main"],"placement":{"host":"one"},"follow":"notes",
                    "cwd":"/original","worktree":false,"base":"main","model":"old",
                    "wake_kinds":["question"]
                }},
                "orchestration":{"branch":"agent/{agent}","worktree":".worktrees/{agent}"}
            });
            for layer in [Layer::User, Layer::Local] {
                for (field, changed) in [
                    ("role", json!("reviewer")),
                    ("reports_to", json!("other")),
                    ("wake_kinds", json!(["note"])),
                    ("protect", json!([])),
                    ("placement", json!({"host":"two"})),
                    ("follow", json!("merge")),
                    ("cwd", json!("/other")),
                    ("worktree", json!(true)),
                    ("base", json!("other")),
                    ("goal", json!("goal-other")),
                ] {
                    let patch = Input::new(
                        Origin::value(layer),
                        json!({"agents":{"worker":{(field):changed}}}),
                    )
                    .unwrap();
                    assert_eq!(
                        check_authority_override(&authored, &patch)
                            .unwrap_err()
                            .code,
                        "run.authority_override",
                        "{harness} {layer:?} {field}"
                    );
                }
                for field in ["branch", "worktree"] {
                    let patch = Input::new(
                        Origin::value(layer),
                        json!({"orchestration":{(field):"other/{agent}"}}),
                    )
                    .unwrap();
                    assert_eq!(
                        check_authority_override(&authored, &patch)
                            .unwrap_err()
                            .code,
                        "run.authority_override"
                    );
                }
                for patch in [json!({"agents":null}), json!({"orchestration":null})] {
                    let patch = Input::new(Origin::value(layer), patch).unwrap();
                    assert_eq!(
                        check_authority_override(&authored, &patch)
                            .unwrap_err()
                            .code,
                        "run.authority_override"
                    );
                }
                let allowed = Input::new(
                    Origin::value(layer),
                    json!({"agents":{"worker":{"role":"worker","model":"new"}}}),
                )
                .unwrap();
                check_authority_override(&authored, &allowed).unwrap();
                let inactive = Input::new(
                    Origin::value(layer),
                    json!({"agents":{"other":{"role":"reviewer","cwd":"/other"}}}),
                )
                .unwrap();
                check_authority_override(&authored, &inactive).unwrap();
            }
        }
    }

    #[test]
    fn flags_cannot_change_a_committed_agent_but_can_create_an_ad_hoc_one() {
        let authored = json!({"agents":{"worker":{"role":"worker","cwd":"/work"}}});
        for patch in [
            json!({"agents":{"worker":{"role":"reviewer"}}}),
            json!({"agents":{"worker":{"cwd":"/other"}}}),
            json!({"agents":null}),
            json!({"orchestration":{"branch":"other/{agent}"}}),
        ] {
            let patch = Input::new(Origin::value(Layer::Flags), patch).unwrap();
            assert_eq!(
                check_authority_override(&authored, &patch)
                    .unwrap_err()
                    .code,
                "run.authority_override"
            );
        }
        for patch in [
            json!({"agents":{"worker":{"role":"worker","model":"new"}}}),
            json!({"agents":{"adhoc":{"role":"worker","cwd":"/adhoc"}}}),
        ] {
            let patch = Input::new(Origin::value(Layer::Flags), patch).unwrap();
            check_authority_override(&authored, &patch).unwrap();
        }
    }

    #[test]
    fn a_layer_that_sets_no_agents_or_orchestration_passes_and_the_rest_are_still_checked() {
        let authored = json!({
            "agents":{"worker":{"role":"worker","cwd":"/work","policy":{"env":{"A":"1"}}}},
            "orchestration":{"branch":"agent/{agent}"}
        });
        for layer in [Layer::User, Layer::Local, Layer::Flags] {
            for patch in [
                json!({}),
                json!({"projections":{"agents_md":false}}),
                json!({"coordination":{"agents":{"x":1}}}),
            ] {
                let patch = Input::new(Origin::value(layer), patch).unwrap();
                check_authority_override(&authored, &patch).unwrap();
            }
            // Only the two top-level keys can reach a compared field, and a
            // layer that names either is compared in full.
            for patch in [
                json!({"agents":{"worker":{"policy":{"env":{"A":"2"}}}}}),
                json!({"agents":{"defaults":{"env":{"B":"1"}}}}),
                json!({"orchestration":{"worktree":".other/{agent}"}}),
            ] {
                let patch = Input::new(Origin::value(layer), patch).unwrap();
                assert_eq!(
                    check_authority_override(&authored, &patch)
                        .unwrap_err()
                        .code,
                    "run.authority_override",
                    "{layer:?} {:?}",
                    patch.value
                );
            }
        }
    }
}
