//! An operation's one function, `fn(&Call, &Req) -> Report<Data>`, as the
//! [`mdkg_ops::Handler`] the registry holds for every interface: it
//! decodes a JSON request and encodes its data, or, for a linked host's
//! typed run ([`Call::run_as`]), takes the host's typed request and leaves
//! its data unencoded. A stream operation's are `fn(&Call, &Req) ->
//! Subscribed<E, R>` and [`mdkg_ops::StreamHandler`] ([`Call::stream_as`]).

use std::any::{Any, TypeId};
use std::cell::RefCell;

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::ErrorKind;
use mdkg_ops::sub::Opened;
use mdkg_ops::{GraphRef, OpSpec, Report, Request};
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Call;
use crate::sub::Subscribed;

/// The registry's [`mdkg_ops::Handler`] for a typed operation
/// `fn(&Call, &Req) -> Report<Data>`, where `Req` deserializes from the
/// operation's canonical request and `Data` serializes to its result. The
/// JSON form only decodes, calls the typed function and encodes, so the
/// two can't differ.
#[macro_export]
macro_rules! op {
    ($typed:path) => {{
        fn json(
            _ctx: &::mdkg_ops::Ctx,
            graph: &dyn ::mdkg_ops::GraphRef,
            request: &::mdkg_ops::Request,
        ) -> ::mdkg_ops::Report {
            $crate::op::json(graph, request, $typed)
        }
        ::mdkg_ops::Handler(json)
    }};
}

/// The registry's [`mdkg_ops::StreamHandler`] for a typed stream
/// operation `fn(&Call, &Req) -> Subscribed<E, R>`,
/// where `Req` deserializes from the operation's canonical request, each
/// event `E` serializes to the JSON its CLI command prints, and a
/// refusal's data `R` to the data its envelope carries. The JSON
/// form only decodes, opens the typed subscription and encodes its events
/// ([`crate::sub::Subscription::into_feed`]), so the two can't differ.
#[macro_export]
macro_rules! stream {
    ($typed:path) => {{
        fn json(
            _ctx: &::mdkg_ops::Ctx,
            graph: &dyn ::mdkg_ops::GraphRef,
            request: &::mdkg_ops::Request,
        ) -> ::mdkg_ops::sub::Opened {
            $crate::op::json_stream(graph, request, $typed)
        }
        ::mdkg_ops::StreamHandler(json)
    }};
}

/// [`op!`] for the kernel's own rows ([`crate::registry`]): the handler
/// runs only under the registry row of that name, never under a host's
/// launcher row that borrows it, nor called directly from a host's
/// handler.
macro_rules! kernel_op {
    ($typed:path) => {{
        fn json(
            _ctx: &::mdkg_ops::Ctx,
            graph: &dyn ::mdkg_ops::GraphRef,
            request: &::mdkg_ops::Request,
        ) -> ::mdkg_ops::Report {
            $crate::op::run_json(graph, request, $typed, true)
        }
        ::mdkg_ops::Handler(json)
    }};
}
pub(crate) use kernel_op;

/// The canonical request and envelope schemas of the function a row runs.
pub(crate) fn mcp_schemas<Req: JsonSchema + DeserializeOwned, Data: JsonSchema>(
    id: &str,
    _: fn(&Call, &Req) -> Report<Data>,
) -> (Value, Value) {
    #[cfg(test)]
    SCHEMA_DECODER.set(Some(|request| decode::<Req>(request).map(drop)));
    let input = SchemaSettings::draft2020_12()
        .for_deserialize()
        .into_generator()
        .into_root_schema_for::<Req>();
    (input.into(), crate::envelope::schema::<Data>(id).into())
}

#[cfg(test)]
pub(crate) type RequestDecoder = fn(&Request) -> Result<(), Report<()>>;

#[cfg(test)]
thread_local! {
    // The same request type and decoder as the row's handler, without
    // opening a graph or executing the operation while testing a schema.
    static SCHEMA_DECODER: std::cell::Cell<Option<RequestDecoder>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
pub(crate) fn mcp_schema_and_decoder(op: &OpSpec) -> (Value, RequestDecoder) {
    SCHEMA_DECODER.take();
    let schemas = op.mcp_schemas.expect("generated tool");
    let (input, _) = (schemas.generate)(op.output_schema);
    (input, SCHEMA_DECODER.take().expect("request decoder"))
}

/// [`stream!`] for the kernel's own rows, as [`kernel_op!`] is.
macro_rules! kernel_stream {
    ($typed:path) => {{
        fn json(
            _ctx: &::mdkg_ops::Ctx,
            graph: &dyn ::mdkg_ops::GraphRef,
            request: &::mdkg_ops::Request,
        ) -> ::mdkg_ops::sub::Opened {
            $crate::op::run_json_stream(graph, request, $typed, true)
        }
        ::mdkg_ops::StreamHandler(json)
    }};
}
pub(crate) use kernel_stream;

/// The body of every [`op!`] handler: `request` decoded into `Req`, the
/// typed function run in the call `graph` is, and its data encoded. For a
/// linked host's typed run ([`Call::run_as`]), the request is the one the
/// host passed and the data is left for it unencoded.
#[doc(hidden)]
pub fn json<Req, Data>(
    graph: &dyn GraphRef,
    request: &Request,
    typed: fn(&Call, &Req) -> Report<Data>,
) -> Report
where
    Req: DeserializeOwned + 'static,
    Data: Serialize + Send + 'static,
{
    run_json(graph, request, typed, false)
}

/// [`json`], for the kernel's own row when `kernel` ([`kernel_op!`]).
pub(crate) fn run_json<Req, Data>(
    graph: &dyn GraphRef,
    request: &Request,
    typed: fn(&Call, &Req) -> Report<Data>,
    kernel: bool,
) -> Report
where
    Req: DeserializeOwned + 'static,
    Data: Serialize + Send + 'static,
{
    let call = match called(graph, request) {
        Ok(call) => call,
        Err(refused) => return refused.into_json(),
    };
    let given = match taken(call, request, kernel) {
        Ok(given) => given,
        Err(refused) => return refused,
    };
    if let Some(given) = given {
        // Both types are checked before the function runs, so a typed
        // run that can't take the reply writes nothing.
        let req = match given.take::<Req, Data>(None) {
            Ok(req) => req,
            Err(what) => return crate::call::mistyped(request.op, what),
        };
        let Report {
            data,
            diagnostics,
            failure,
            busy,
        } = typed(call, &req);
        leave(data.map(|data| Box::new(data) as Held));
        return Report {
            data: None,
            diagnostics,
            failure,
            busy,
        };
    }
    let req = match decode::<Req>(request) {
        Ok(req) => req,
        Err(refused) => return refused.into_json(),
    };
    let Report {
        data,
        diagnostics,
        failure,
        busy,
    } = typed(call, &req);
    let data = match data.map(serde_json::to_value).transpose() {
        Ok(data) => data,
        Err(e) => {
            return Report::refused(
                ErrorKind::Failure,
                Diagnostic::error(
                    Code::ApiUnsupported,
                    format!("`{}`'s result can't be encoded: {e}", request.op),
                ),
            );
        }
    };
    Report {
        data,
        diagnostics,
        failure,
        busy,
    }
}

/// A typed value a linked host's typed run passes to, or takes back from,
/// its operation's handler.
pub(crate) type Held = Box<dyn Any + Send>;

/// A linked host's typed request ([`Call::run_as`], [`Call::stream_as`]),
/// with the types it takes back: the handler's data (a stream's event) and
/// a stream refusal's data.
pub(crate) struct Typed {
    pub(crate) request: Held,
    pub(crate) data: TypeId,
    pub(crate) refusal: Option<TypeId>,
}

impl Typed {
    /// The request as `Req`, when `Req`, `D` (the data or event) and
    /// `refusal` are the handler's own types; else which one isn't.
    fn take<Req: 'static, D: 'static>(self, refusal: Option<TypeId>) -> Result<Req, &'static str> {
        if !self.request.is::<Req>() {
            return Err("request");
        }
        if self.data != TypeId::of::<D>() {
            return Err(if refusal.is_some() { "event" } else { "reply" });
        }
        if self.refusal != refusal {
            return Err("refusal");
        }
        self.request
            .downcast::<Req>()
            .map(|req| *req)
            .map_err(|_| "request")
    }
}

/// One run of a registry handler by [`Call::run`] or [`Call::stream`]:
/// the call it runs in, the row it was admitted under, and a linked
/// host's typed request.
struct Invocation {
    call: usize,
    op: &'static OpSpec,
    typed: Option<Typed>,
}

thread_local! {
    /// The invocation [`invoke`] is about to hand its handler, until that
    /// handler takes it on entry ([`taken`]). Only `Call::run` and
    /// `Call::stream` set it, immediately before they call the handler, on
    /// the handler's own thread: no other invocation, and no other caller
    /// of a handler, can reach it.
    static PENDING: RefCell<Option<Invocation>> = const { RefCell::new(None) };
    /// The typed reply the handler left for its invocation ([`leave`]),
    /// until [`invoke`] takes it as the handler returns.
    static REPLY: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// `run` (the handler's call) as one invocation of `op`'s row in `call`,
/// with `typed`, and the typed reply its handler left. The thread's own pending
/// invocation and reply, if a handler that runs another operation is
/// running here, are kept and put back, a panic included.
pub(crate) fn invoke<T>(
    call: &Call,
    op: &'static OpSpec,
    typed: Option<Typed>,
    run: impl FnOnce() -> T,
) -> (T, Option<Held>) {
    /// Puts back what was pending and left before this invocation.
    struct Restore(Option<Invocation>, Option<Held>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PENDING.with(|p| *p.borrow_mut() = self.0.take());
            REPLY.with(|r| *r.borrow_mut() = self.1.take());
        }
    }
    let invocation = Invocation {
        call: std::ptr::from_ref(call) as usize,
        op,
        typed,
    };
    let before = PENDING.with(|p| p.borrow_mut().replace(invocation));
    let left = REPLY.with(|r| r.borrow_mut().take());
    let restore = Restore(before, left);
    let out = run();
    let reply = REPLY.with(|r| r.borrow_mut().take());
    drop(restore);
    (out, reply)
}

/// The invocation `Call::run` or `Call::stream` handed this handler in
/// `call`, taken, and its typed request when it has one. A handler called
/// any other way (its row's handler borrowed and called with a call of
/// its own) has none, and is refused before it decodes anything. A
/// kernel handler (`kernel`) is refused as well when the row it was
/// invoked under isn't the registry's own row of that name: a host's
/// launcher row that borrows it, or a host's handler that calls it
/// directly inside its own invocation, would run it under admission that
/// isn't its own.
fn taken(call: &Call, request: &Request, kernel: bool) -> Result<Option<Typed>, Report> {
    let invocation = PENDING.with(|p| p.borrow_mut().take());
    match invocation {
        Some(invocation)
            if invocation.call == std::ptr::from_ref(call) as usize
                && (!kernel
                    || crate::registry::find(invocation.op.name)
                        .is_some_and(|row| std::ptr::eq(row, invocation.op))) =>
        {
            Ok(invocation.typed)
        }
        _ => Err(Report::refused(
            ErrorKind::Usage,
            Diagnostic::error(
                Code::ApiUnsupported,
                format!(
                    "`{}`'s handler runs only through `Call::run` or `Call::stream`, \
                     under its own registry row",
                    request.op
                ),
            ),
        )),
    }
}

/// Leaves a typed run's reply for its invocation ([`invoke`]).
fn leave(reply: Option<Held>) {
    REPLY.with(|r| *r.borrow_mut() = reply);
}

/// The W3C `traceparent` this process was given (the CLI's
/// `--traceparent`, else its `$TRACEPARENT`; an MCP server's session's),
/// read outside any call: what an interface passes to
/// [`Call::with_traceparent`] for a caller whose trace is the process's
/// own. `serve` passes none: its own trace is no caller's.
pub fn process_traceparent() -> Option<String> {
    mdkg_coord_sqlite::log::record_traceparent()
}

/// A finished operation's result as its report: its data and
/// diagnostics, or its failure.
pub(crate) fn done<T>(ran: crate::chain::Done<T>) -> Report<T> {
    match ran {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e) => failed(e),
    }
}

/// A failure as an operation's report.
pub fn failed<T>(e: mdkg_graph::GraphError) -> Report<T> {
    Report::refused(e.kind, *e.diagnostic)
}

// What the value helpers below say of a value that doesn't fit: never the
// value itself, which may be anything a caller typed, a credential
// included (the boundary rule on credentials). [`decode`] passes on only
// messages that start with "expected ".
const WHOLE: &str = "expected a whole number of 0 or more";
const SIGNED: &str = "expected a whole number";
const SWITCH: &str = "expected true or false";
const NAMES: &str = "expected a name or a list of names";

/// A whole number a request may give as a number or as its digits: the
/// CLI and a query give every value as text, and a JSON body a number.
pub fn count<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => {
            n.as_u64().map(Some).ok_or_else(|| D::Error::custom(WHOLE))
        }
        Some(serde_json::Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| D::Error::custom(WHOLE)),
        Some(_) => Err(D::Error::custom(WHOLE)),
    }
}

/// A whole number that may be negative, given as a number or as its
/// digits, for a limit the operation itself refuses when it's under 1.
pub(crate) fn signed<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => {
            n.as_i64().map(Some).ok_or_else(|| D::Error::custom(SIGNED))
        }
        Some(serde_json::Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| D::Error::custom(SIGNED)),
        Some(_) => Err(D::Error::custom(SIGNED)),
    }
}

/// A switch, given as `true` or `false`, or as that text (a query's).
pub(crate) fn flag<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(b),
        Some(serde_json::Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        Some(_) => Err(D::Error::custom(SWITCH)),
    }
}

/// A list of names, given as an array or as one text of comma-separated
/// names (a query's, or an MCP tool's), split at each comma as the CLI's
/// comma-separated flags are, and checked by the operation as the CLI
/// checks each.
pub(crate) fn list<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    let split = |s: &str| -> Vec<String> { s.split(',').map(str::to_owned).collect() };
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(s)) => Ok(split(&s)),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    serde_json::Value::String(s) => out.extend(split(&s)),
                    _ => return Err(D::Error::custom(NAMES)),
                }
            }
            Ok(out)
        }
        Some(_) => Err(D::Error::custom(NAMES)),
    }
}

/// A list a request may give as one string or as an array of them, each
/// kept whole: a repeated flag's values (`--text`, `--node`), which, unlike
/// [`list`]'s names, may hold commas.
pub(crate) fn one_or_many<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(s)) => Ok(vec![s]),
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s),
                other => Err(D::Error::custom(format!(
                    "{} in the list isn't a string",
                    kind_of(&other)
                ))),
            })
            .collect(),
        Some(other) => Err(D::Error::custom(format!(
            "{} isn't a string or a list of them",
            kind_of(&other)
        ))),
    }
}

/// What kind of JSON value `v` is, for a refusal to name in place of the
/// value: a request may carry a credential in any field, and a refusal
/// reaches the caller's output and logs.
pub(crate) fn kind_of(v: &serde_json::Value) -> &'static str {
    use serde_json::Value;
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

/// A flag a request may give as a boolean or as its text, `"true"` or
/// `"false"`: a query gives every value as text, and a JSON body a
/// boolean. Absent, it's off.
pub(crate) fn switch<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(b),
        Some(serde_json::Value::String(s)) => match s.trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(D::Error::custom("the text given isn't true or false")),
        },
        Some(other) => Err(D::Error::custom(format!(
            "{} isn't true or false",
            kind_of(&other)
        ))),
    }
}

/// The body of every [`stream!`] handler: `request` decoded into `Req`,
/// and the typed subscription opened in the call `graph` is, in its JSON
/// form; a refusal's data encoded as a report's is.
#[doc(hidden)]
pub fn json_stream<Req, E, R>(
    graph: &dyn GraphRef,
    request: &Request,
    typed: fn(&Call, &Req) -> Subscribed<E, R>,
) -> Opened
where
    Req: DeserializeOwned + 'static,
    E: Serialize + Send + 'static,
    R: Serialize + Send + 'static,
{
    run_json_stream(graph, request, typed, false)
}

/// [`json_stream`], for the kernel's own row when `kernel`
/// ([`kernel_stream!`]).
pub(crate) fn run_json_stream<Req, E, R>(
    graph: &dyn GraphRef,
    request: &Request,
    typed: fn(&Call, &Req) -> Subscribed<E, R>,
    kernel: bool,
) -> Opened
where
    Req: DeserializeOwned + 'static,
    E: Serialize + Send + 'static,
    R: Serialize + Send + 'static,
{
    let call = called(graph, request).map_err(IntoJson::into_json)?;
    if let Some(given) = taken(call, request, kernel)? {
        // The request, event and refusal types are checked before the
        // subscription opens.
        let req = match given.take::<Req, E>(Some(std::any::TypeId::of::<R>())) {
            Ok(req) => req,
            Err(what) => return Err(crate::call::mistyped(request.op, what)),
        };
        return match typed(call, &req) {
            Ok(sub) => {
                leave(Some(Box::new(sub)));
                Ok(crate::sub::kept())
            }
            Err(Report {
                data,
                diagnostics,
                failure,
                busy,
            }) => {
                leave(data.map(|data| Box::new(data) as Held));
                Err(Report {
                    data: None,
                    diagnostics,
                    failure,
                    busy,
                })
            }
        };
    }
    let req = decode::<Req>(request).map_err(IntoJson::into_json)?;
    match typed(call, &req) {
        Ok(sub) => Ok(sub.into_feed()),
        Err(Report {
            data,
            diagnostics,
            failure,
            busy,
        }) => Err(match data.map(serde_json::to_value).transpose() {
            Ok(data) => Report {
                data,
                diagnostics,
                failure,
                busy,
            },
            Err(e) => Report::refused(
                ErrorKind::Failure,
                Diagnostic::error(
                    Code::ApiUnsupported,
                    format!("`{}`'s refusal can't be encoded: {e}", request.op),
                ),
            ),
        }),
    }
}

/// The call a handler was given as its graph.
fn called<'g>(graph: &'g dyn GraphRef, request: &Request) -> Result<&'g Call, Report<()>> {
    // `Call::run` and `Call::stream` give a handler its own call; nothing
    // else reaches one.
    graph.as_any().downcast_ref::<Call>().ok_or_else(|| {
        Report::refused(
            ErrorKind::Usage,
            Diagnostic::error(
                Code::ApiUnsupported,
                format!("`{}` runs only through a call on a graph", request.op),
            ),
        )
    })
}

/// A handler's request as `Req`.
fn decode<Req: DeserializeOwned>(request: &Request) -> Result<Req, Report<()>> {
    serde_json::from_value(request.body.clone()).map_err(|e| {
        Report::refused(
            ErrorKind::Usage,
            Diagnostic::error(
                Code::UsageInvalidArguments,
                format!("the request doesn't fit `{}`: {}", request.op, misfit(&e)),
            ),
        )
    })
}

/// Why a request didn't decode, without quoting anything it gave: serde
/// names the value or key that didn't fit, and a caller's value or key may
/// be a credential (the boundary rule on credentials). It keeps what the
/// request type itself names (the kind of value it expected, the fields it
/// takes or lacks) and the value helpers' own words; anything else becomes
/// one fixed sentence.
pub fn misfit(e: &serde_json::Error) -> String {
    let message = e.to_string();
    // The last one: a value quoted before it may hold the same words.
    let expected = |what: &str| match message.rsplit_once(", expected ") {
        Some((_, rest)) => format!("{what}; expected {rest}"),
        None => what.to_string(),
    };
    if message.starts_with("expected ") || message.starts_with("missing field `") {
        message
    } else if message.starts_with("invalid type: ") {
        expected("a value is of the wrong type")
    } else if message.starts_with("invalid value: ") || message.starts_with("unknown variant ") {
        expected("a value isn't one it takes")
    } else if message.starts_with("unknown field ") {
        expected("an argument isn't one it takes")
    } else if message.starts_with("invalid length ") {
        expected("a list has the wrong length")
    } else {
        "a value doesn't fit".to_string()
    }
}

/// A refusal, which carries no data, as any operation's report.
trait IntoJson {
    fn into_json(self) -> Report;
}

impl IntoJson for Report<()> {
    fn into_json(self) -> Report {
        Report {
            data: None,
            diagnostics: self.diagnostics,
            failure: self.failure,
            busy: self.busy,
        }
    }
}

#[cfg(test)]
mod replies;

#[cfg(test)]
pub(crate) use replies::round_trip::{instance as schema_instance, widest as schema_width};

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::misfit;

    #[derive(Debug, serde::Deserialize)]
    struct Limits {
        #[serde(default, deserialize_with = "super::count")]
        _limit: Option<u64>,
        #[serde(default, deserialize_with = "super::switch")]
        _all: bool,
    }

    /// A refused count or flag is named by its kind, never echoed: a
    /// refusal reaches the caller's output and logs.
    #[test]
    fn a_refused_count_or_flag_is_never_echoed() {
        let secret = concat!("sk-", "live-", "0123456789abcdef");
        for body in [
            json!({"_limit": secret}),
            json!({"_limit": {"token": secret}}),
            json!({"_all": secret}),
            json!({"_all": [secret]}),
        ] {
            let e = serde_json::from_value::<Limits>(body.clone())
                .expect_err("refused")
                .to_string();
            assert!(!e.contains(secret), "{body}: {e}");
        }
        assert!(serde_json::from_value::<Limits>(json!({"_limit": "12", "_all": "true"})).is_ok());
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Req {
        #[serde(default, deserialize_with = "super::signed")]
        limit: Option<i64>,
        #[serde(default, deserialize_with = "super::count")]
        after: Option<u64>,
        #[serde(default, deserialize_with = "super::flag")]
        all: bool,
        #[serde(default, deserialize_with = "super::list")]
        kind: Vec<String>,
        #[serde(default)]
        mailbox: Option<String>,
        #[serde(default)]
        order: Option<Order>,
        #[serde(default)]
        size: Option<u32>,
        need: String,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Order {
        Oldest,
    }

    /// Nothing a request gave appears in why it didn't decode: not a value
    /// (as text, a number or anything else) and not an unknown key, since
    /// either may be a credential. What the request type names stays.
    #[test]
    fn a_misfit_request_s_message_quotes_nothing_it_gave() {
        let secret = concat!("sk_", "live_", "0123456789abcdef");
        // serde's own words inside the value.
        let tricky = format!("{secret}, expected x");
        let bodies = [
            (
                serde_json::json!({ "need": "x", "limit": secret }),
                "expected a whole number",
            ),
            (
                serde_json::json!({ "need": "x", "after": secret }),
                "expected a whole number of 0 or more",
            ),
            (
                serde_json::json!({ "need": "x", "all": secret }),
                "expected true or false",
            ),
            (
                serde_json::json!({ "need": "x", "kind": { secret: 1 } }),
                "expected a name or a list of names",
            ),
            (
                serde_json::json!({ "need": "x", "kind": [secret, { secret: 1 }] }),
                "expected a name or a list of names",
            ),
            (
                serde_json::json!({ "need": "x", "mailbox": [secret] }),
                "a value is of the wrong type; expected",
            ),
            (
                serde_json::json!({ "need": "x", "order": secret }),
                "a value isn't one it takes; expected",
            ),
            (
                serde_json::json!({ "need": "x", "size": tricky }),
                "a value is of the wrong type; expected u32",
            ),
            (
                serde_json::json!({ "need": "x", "order": tricky }),
                "a value isn't one it takes; expected `oldest`",
            ),
            (
                serde_json::json!({ "need": "x", secret: 1 }),
                "an argument isn't one it takes; expected",
            ),
            (
                serde_json::json!({ "need": secret.len(), "limit": 1 }),
                "a value is of the wrong type; expected",
            ),
            (serde_json::json!({}), "missing field `need`"),
        ];
        for (body, says) in bodies {
            let e = serde_json::from_value::<Req>(body.clone()).expect_err("refused");
            let message = misfit(&e);
            assert!(!message.contains("sk_"), "{body}: {message}");
            assert!(
                !message.contains("23") && !message.contains("expected x"),
                "{body}: {message}"
            );
            assert!(message.starts_with(says), "{body}: {message}");
        }
    }
}
