//! The `new` operation: its request as every interface gives it, its
//! reply, and its handler, which places the node or publishes it.

use std::path::Path;

use mdkg_graph::GraphError;

use crate::record::create::{self, NewSpec};
use crate::record::publish::Effects;

/// What `new` reports: the node's record.
#[derive(Debug, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct NewData {
    #[schemars(with = "crate::records::NodeRecord")]
    pub node: serde_json::Value,
    /// Whether the node's file is in the store's work folder. The JSON
    /// receipt carries only the node record.
    #[serde(skip)]
    #[schemars(skip)]
    pub local: bool,
}

/// Whether the returned node path is in this graph's local work folder.
/// A separate Git directory can give local work a relative path.
pub fn is_local_work_path(root: &Path, path: &str) -> bool {
    let file = root.join(path);
    mdkg_graph::store_work::work_dir(root)
        .ok()
        .flatten()
        .is_some_and(|work| {
            let canonical =
                |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            canonical(&file).starts_with(canonical(&work))
        })
}

/// `new`'s request, as the CLI's arguments name it: the type, the title's
/// words, and the node's fields, lists as the CLI's comma lists.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewRequest {
    pub node_type: String,
    #[serde(deserialize_with = "words")]
    pub title: Vec<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, deserialize_with = "priority")]
    pub priority: Option<i64>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub epic: Option<String>,
    #[serde(default)]
    pub prev: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default, deserialize_with = "words")]
    pub tags: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub owners: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub refs: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub relates: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub blocked_by: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub blocks: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub skills: Vec<String>,
    #[serde(default, deserialize_with = "words")]
    pub scope: Vec<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    /// The node's Markdown body, replacing its template's; the CLI's
    /// `--body-file` reads it from a file or stdin.
    #[serde(default)]
    pub body: Option<String>,
}

impl NewRequest {
    /// The node to make, as the CLI reads its words: `chk` names a
    /// checkpoint, a type is lowercase, a title's words are joined, and a
    /// list takes comma-separated values as the CLI's flags do.
    pub fn spec(&self) -> NewSpec {
        let split = |v: &[String]| -> Vec<String> {
            v.iter()
                .flat_map(|s| s.split(','))
                .map(str::to_string)
                .collect()
        };
        NewSpec {
            node_type: if self.node_type == "chk" {
                "checkpoint".into()
            } else {
                self.node_type.to_lowercase()
            },
            title: self.title.join(" ").trim().to_string(),
            status: self.status.clone(),
            priority: self.priority,
            parent: self.parent.clone(),
            epic: self.epic.clone(),
            prev: self.prev.clone(),
            next: self.next.clone(),
            tags: split(&self.tags),
            owners: split(&self.owners),
            refs: split(&self.refs),
            relates: split(&self.relates),
            blocked_by: split(&self.blocked_by),
            blocks: split(&self.blocks),
            skills: split(&self.skills),
            scope: split(&self.scope),
            kind: self.kind.clone(),
            request_id: self.request_id.clone(),
            body: self.body.clone(),
        }
    }
}

/// Values given as the CLI's words or as one text.
fn words<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        match <Option<Given> as serde::Deserialize>::deserialize(d)? {
            None => Vec::new(),
            Some(Given::One(s)) => vec![s],
            Some(Given::Many(v)) => v,
        },
    )
}

/// A priority given as a number or as its digits (the CLI and a query
/// give every value as text).
fn priority<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Given {
        Number(i64),
        Text(String),
    }
    match <Option<Given> as serde::Deserialize>::deserialize(d)? {
        None => Ok(None),
        Some(Given::Number(n)) => Ok(Some(n)),
        Some(Given::Text(t)) => t
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| serde::de::Error::custom("`priority` must be a whole number")),
    }
}

/// `new`: a node made from its template and placed, or published on the
/// graph ref; its record as `show` gives it.
pub(crate) fn new(call: &crate::Call, req: &NewRequest) -> crate::Report<NewData> {
    use crate::GraphRef;
    let lease = match crate::leases::inputs::Inputs::of(call) {
        Ok(lease) => lease,
        Err(error) => return crate::op::failed(error),
    };
    let mut notices = Vec::new();
    let result = (|| -> Result<crate::Report<NewData>, GraphError> {
        let repo = lease.repo(call.root())?;
        crate::leases::repo::require_writable(&repo.top, repo.mode.is_some())?;
        let config = mdkg_graph::config::load(&repo.root)?;
        if let Some(body) = &req.body {
            create::check_body(&config, body)?;
        }
        let spec = req.spec();
        if create::folder_for(&spec.node_type).is_some() {
            create::require_node_writer(&repo, &config, &spec.node_type)?;
        }
        let actor = repo.actor(lease.actor.clone());
        let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
        let now = lease.clock.now_ms;
        repo.observe(&mut store, now)?;
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: crate::record::publish::RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        let created =
            create::create_with_config(&repo, &mut store, &actor, &spec, config, now, &mut fx);
        notices.append(&mut fx.notices);
        let (id, _) = created?;
        let (node, warnings) = crate::record::done::node_value(call, &repo, &id, &mut notices)?;
        let local = node["path"]
            .as_str()
            .is_some_and(|path| is_local_work_path(&repo.root, path));
        let mut report = crate::Report::ok(NewData { node, local });
        report.diagnostics.extend(warnings);
        Ok(report)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}
