//! The output contract every interface answers with (T3 HOSTENTRY): one
//! envelope per command, with coded diagnostics. The CLI prints it with
//! `--json`; MCP and serve answer it for a call their host ran in process,
//! so a host linking only mdkg-api answers what `mdkg` prints.

use std::borrow::Cow;

use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_ops::{OpSpec, Report};
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;
use serde_json::{Value, json};

use crate::records::display_ref;

/// A diagnostic code, serialized as its dotted name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeName(pub Code);

impl Serialize for CodeName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0.as_str())
    }
}

impl JsonSchema for CodeName {
    fn schema_name() -> Cow<'static, str> {
        "Code".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let names: Vec<&str> = Code::ALL.iter().map(|c| c.as_str()).collect();
        schemars::json_schema!({
            "description": "A stable diagnostic code.",
            "type": "string",
            "enum": names,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SeverityName {
    Error,
    Warning,
    Info,
}

impl From<Severity> for SeverityName {
    fn from(s: Severity) -> Self {
        match s {
            Severity::Error => SeverityName::Error,
            Severity::Warning => SeverityName::Warning,
            Severity::Info => SeverityName::Info,
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LocationOut {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DiagnosticOut {
    pub code: CodeName,
    pub severity: SeverityName,
    /// Relative to the repository root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 1-based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The node's id (`ws:id` outside the root workspace).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The actors it's about (a lease's holders): names other actors
    /// chose, so data, never part of the message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub holders: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<LocationOut>,
    /// What it's about, as data, so a caller needn't parse `message`:
    /// one field per fact kind, omitted when it holds none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facts: Option<FactsOut>,
}

/// A diagnostic's facts, by kind. The kinds are closed, each with one
/// fixed shape; a kind is added in a minor release and never reshaped.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FactsOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub armed_for_secs: Option<u64>,
    /// Turns that may still run (`run.harness_orphaned`), each as
    /// `agents status --json` lists it in `harness_turns`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<TurnFactOut>,
}

/// A turn that may still run: an `agents status --json` `harness_turns`
/// item, field for field.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TurnFactOut {
    pub turn_id: String,
    /// `live`, `orphaned` or `uncertain`.
    pub state: String,
    /// The harness's pid and the group it leads, once spawned.
    pub pid: Option<u32>,
    pub group: Option<u32>,
    /// The turn's term, when it has one.
    pub deadline: Option<String>,
    /// The code the turn is held under, when no launcher runs it.
    pub code: Option<String>,
}

impl From<&mdkg_format::Facts> for FactsOut {
    fn from(f: &mdkg_format::Facts) -> Self {
        Self {
            armed_for_secs: f.armed_for_secs,
            turns: f
                .turns
                .iter()
                .map(|t| TurnFactOut {
                    turn_id: t.turn_id.clone(),
                    state: t.state.clone(),
                    pid: t.pid,
                    group: t.group,
                    deadline: t.deadline.clone(),
                    code: t.code.clone(),
                })
                .collect(),
        }
    }
}

impl From<&Diagnostic> for DiagnosticOut {
    fn from(d: &Diagnostic) -> Self {
        Self {
            code: CodeName(d.code),
            severity: d.severity.into(),
            path: d.path.clone(),
            line: d.line,
            node: d.node.as_deref().map(display_ref),
            message: d.message.clone(),
            hint: d.hint.clone(),
            holders: d.holders.clone(),
            related: d
                .related
                .iter()
                .map(|l| LocationOut {
                    path: l.path.clone(),
                    line: l.line,
                })
                .collect(),
            facts: (!d.facts.is_empty()).then(|| FactsOut::from(&d.facts)),
        }
    }
}

/// Every command's JSON output.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Envelope<T> {
    /// `mdkg.<command>.v<major>`.
    pub schema: String,
    /// False exactly when there is an error diagnostic; the exit code is
    /// non-zero exactly when this is false.
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    pub diagnostics: Vec<DiagnosticOut>,
}

/// `command`'s envelope schema id: `mdkg.<command>.v1`.
pub fn schema_id(command: &str) -> String {
    format!("mdkg.{command}.v1")
}

/// The schema of the envelope carrying a serialized operation result.
pub fn schema<T: JsonSchema>(id: &str) -> Schema {
    let mut schema = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<Envelope<T>>();
    schema.insert("title".into(), json!(id));
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.insert(
            "schema".into(),
            json!({ "description": "`mdkg.<command>.v<major>`.", "const": id }),
        );
    }
    schema
}

/// The envelope `command`'s report prints as with `--json`. It adds no
/// notices: the CLI adds its process's own first.
pub fn envelope<T>(command: &str, report: Report<T>) -> Envelope<T> {
    Envelope {
        schema: schema_id(command),
        ok: report.failure.is_none(),
        data: report.data,
        diagnostics: report.diagnostics.iter().map(DiagnosticOut::from).collect(),
    }
}

/// What MCP and serve answer for `op`'s report: its command's envelope,
/// as JSON.
pub fn answer(op: &OpSpec, report: Report<Value>) -> Value {
    serde_json::to_value(envelope(&op.cli.join("."), report)).unwrap_or(Value::Null)
}
