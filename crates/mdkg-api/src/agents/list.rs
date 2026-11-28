//! `agents list`: the agents the layered settings define, each with the
//! layer that defines it and every layer with an entry for it. It reads
//! what `config show` reads, where that runs (a folder operation: no
//! graph is opened, and no project is needed). Nothing is probed and no
//! saved state is read.

use std::collections::BTreeSet;
use std::path::PathBuf;

use mdkg_format::settings::{Input, Layer};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Call;
use crate::config::{Layered, SourceLayer, layered, ref_mode_root};
use crate::redact::{self, display_text};

/// One agent the layered settings name, for `agents list`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListedAgent {
    /// The agent's name; one that looks like a credential is
    /// `[redacted key <n>]`, numbered within this list.
    pub name: String,
    /// The layer that defines it: `project` for a committed definition
    /// file (`.mdkg/agents/<name>.json`) or an inline entry in the project
    /// config; otherwise the first of `user` and `local` that names it.
    pub defined_in: SourceLayer,
    /// Defined by its own committed file rather than inline in the config.
    pub file_backed: bool,
    /// Every layer whose own settings have an entry for it (the project
    /// layer: the project config or a definition file), in precedence order:
    /// a layer counts even where a higher one overrides each field it sets.
    pub layers: Vec<SourceLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The authored mail kinds that may start a turn; absent uses defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_kinds: Option<Vec<String>>,
}

/// `agents list`: the agents the settings define.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListData {
    pub agents: Vec<ListedAgent>,
    pub config_warnings: Vec<String>,
}

/// `agents list`'s request: it takes no arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {}

/// The `agents.list` operation, in its folder ([`crate::Call::folder`]):
/// the settings `config show` reads there, with the call's environment,
/// and ref mode as the folder's own repository sets it.
pub(crate) fn handle(call: &Call, _req: &ListRequest) -> Report<ListData> {
    match layered(call.folder(), call.env(), ref_mode_root) {
        Ok(layered) => Report::ok(ListData {
            agents: listed(&layered),
            config_warnings: layered.warnings.iter().map(|w| display_text(w)).collect(),
        }),
        Err(e) => crate::op::failed(super::display_error(e)),
    }
}

/// The agents `layered` names, with their layers; values are redacted as
/// `config show` redacts them. Shared with `config metadata`.
pub fn listed(layered: &Layered) -> Vec<ListedAgent> {
    let Layered {
        effective,
        sources,
        definition_names,
        project_defines,
        ..
    } = layered;
    // The names each layer's own input gives: an effective leaf keeps
    // only the winning layer, so a field every layer sets would hide the
    // others (Terra #20933). The project layer is the project config's
    // entries and the definition files. An entry that is `null` removes
    // the agent rather than defining it, so that layer doesn't count.
    let named_in = |layer: Layer, path: &Option<PathBuf>| -> BTreeSet<String> {
        path.as_deref()
            .and_then(|p| Input::read(layer, p).ok().flatten())
            .and_then(|input| {
                input
                    .value
                    .get("agents")
                    .and_then(Value::as_object)
                    .map(|a| {
                        a.iter()
                            .filter(|(_, v)| !v.is_null())
                            .map(|(k, _)| k.clone())
                            .collect()
                    })
            })
            .unwrap_or_default()
    };
    let by_layer = [
        (SourceLayer::User, named_in(Layer::User, &sources.user)),
        (SourceLayer::Project, project_defines.clone()),
        (SourceLayer::Local, named_in(Layer::Local, &sources.local)),
    ];
    let mut names: BTreeSet<String> = effective
        .values
        .get("agents")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|a| {
            a.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| k.clone())
        })
        .collect();
    for (_, named) in &by_layer {
        names.extend(named.iter().cloned());
    }
    names.remove("defaults");
    // Each entry is read raw and redacted on its own, and a name that looks
    // like a credential gets a label from one count over this list that
    // skips every name shown as it is. No entry is looked up by a label,
    // so none can be mistaken for another (Terra #20949, #20956).
    let taken: BTreeSet<&String> = names
        .iter()
        .filter(|n| !redact::key_looks_secret(n))
        .collect();
    let mut count = 0;
    let mut listed = Vec::new();
    for name in &names {
        let at = format!("/agents/{}", name.replace('~', "~0").replace('/', "~1"));
        let layers: Vec<SourceLayer> = by_layer
            .iter()
            .filter(|(_, named)| named.contains(name))
            .map(|(layer, _)| *layer)
            .collect();
        let file_backed = definition_names.contains(name);
        let defined_in = if file_backed || project_defines.contains(name) {
            SourceLayer::Project
        } else {
            layers.first().copied().unwrap_or(SourceLayer::Project)
        };
        let secret_name = redact::key_looks_secret(name);
        let shown = effective.values.pointer(&at).cloned().map(|mut entry| {
            redact::entry(&mut entry, &at, secret_name);
            entry
        });
        let field = |f: &str| {
            shown
                .as_ref()
                .and_then(|e| e.get(f))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let shown_name = if secret_name {
            loop {
                count += 1;
                let label = redact::key_name(count);
                if !taken.contains(&label) {
                    break label;
                }
            }
        } else {
            name.clone()
        };
        listed.push(ListedAgent {
            name: shown_name,
            defined_in,
            file_backed,
            layers,
            harness: field("harness"),
            role: field("role"),
            wake_kinds: shown
                .as_ref()
                .and_then(|entry| entry.get("wake_kinds"))
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
        });
    }
    listed
}
