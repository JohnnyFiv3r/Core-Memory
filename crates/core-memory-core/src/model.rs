//! Model bindings and the injected model transport (MOD-01, MOD-02, MOD-07).
//!
//! The engine never talks to a provider directly. A binding names a pinned
//! model configuration; a [`ModelTransport`] adapter sends requests for it.
//! Provider SDK types never appear here.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Mutex;

use serde_json::Value;

/// The ID of a call's receipt, as a transport is given it. Re-exported so
/// that an adapter needs this crate alone.
pub use core_memory_contract::CallId;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};

use crate::error::ConfigError;
use crate::ident::is_identifier;

/// A pinned model configuration used for one role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingConfig {
    pub id: String,
    /// Adapter name, for example `anthropic` or `openai-compatible`.
    pub provider: String,
    /// Provider endpoint. Part of the binding's identity.
    pub endpoint: String,
    /// The model to call. Name a pinned snapshot, not an alias: the name is
    /// part of the binding's revision, and an alias changes what it means
    /// without changing the revision.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// The most tokens a reply may use. A binding that reads or judges
    /// must say; one that only embeds has no reply to limit and leaves it
    /// out.
    #[serde(default)]
    pub max_output_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// Spend limits per workspace per UTC day (MOD-05). Without one, calls
    /// are limited only by the work there is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetConfig>,
    /// Operational settings below are excluded from the binding revision,
    /// so tuning them never changes decisions' identity.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Environment variable holding the provider credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// File holding the sign-in of a provider that is signed in to rather
    /// than given a key, such as `openai-chatgpt`. Relative to the config
    /// file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_file: Option<String>,
    /// A request header each call carries its own ID under, such as
    /// `x-client-request-id`, so that a record kept outside the engine can
    /// be matched to the call's receipt after a call that never said how
    /// it ended. The ID is all that is added and it is never part of what
    /// the model reads. Written in lower case. Without it nothing is
    /// added, and nobody can say later what became of such a call: only
    /// its own result can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id_header: Option<String>,
    /// Whether the binding's calls are made as one person's signed-in
    /// account, paid by their own plan, rather than with a key. Set by
    /// whatever builds the binding from its provider, never read from a
    /// config file. Such a binding is a destination of its own (see
    /// [`BindingConfig::destination`]): a plan's terms can limit whose
    /// activity it serves, so a scope allowed to send text to a host with a
    /// key is not thereby allowed to send it on someone's plan.
    #[serde(skip)]
    pub signed_in: bool,
    /// Whether what answers for this binding writes a reply's fields in the
    /// order the schema it is held to lists them in. What a model writes
    /// first it cannot take back, so there the order decides what it has
    /// settled before what: an arrow before the memory it goes to, if that
    /// is how the schema has it. Set as `signed_in` is, from what the
    /// adapter knows of its provider, and never read from a config file.
    #[serde(skip)]
    pub follows_schema_order: bool,
}

/// What a signed-in binding's destination starts with, before the host.
pub const SIGNED_IN_DESTINATION: &str = "signed-in@";

/// Headers a binding may not carry a call's ID under: the ones HTTP or a
/// transport sets for itself. One of them named here would replace a
/// credential or break the request.
const RESERVED_HEADERS: &[&str] = &[
    "accept",
    "anthropic-beta",
    "anthropic-version",
    "api-key",
    "authorization",
    "connection",
    "content-length",
    "content-type",
    "cookie",
    "host",
    "proxy-authorization",
    "transfer-encoding",
    "user-agent",
    "x-api-key",
];

/// Long enough for a full reply. A judge's read is the longest call there
/// is: where measured, a reasoning model wrote 40 tokens a second, replies
/// ran to 3,800 tokens, and one read in four took more than a minute. Two
/// calls of this, and a margin, fit in every reader's default lease.
fn default_timeout_ms() -> u64 {
    120_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    pub max_requests_per_day: u64,
    /// Counted as reserved tokens: what a call may use at most, whether or
    /// not it does.
    pub max_tokens_per_day: u64,
}

/// The decision-affecting part of a binding, hashed into its revision.
#[derive(Serialize)]
pub(crate) struct BindingIdentity<'a> {
    pub provider: &'a str,
    pub endpoint: &'a str,
    pub model: &'a str,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<&'a str>,
    pub max_output_tokens: u32,
    pub seed: Option<u64>,
}

impl BindingConfig {
    pub(crate) fn identity(&self) -> BindingIdentity<'_> {
        BindingIdentity {
            provider: &self.provider,
            endpoint: &self.endpoint,
            model: &self.model,
            temperature: self.temperature,
            reasoning_effort: self.reasoning_effort.as_deref(),
            max_output_tokens: self.max_output_tokens,
            seed: self.seed,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !is_identifier(&self.id) {
            return Err(ConfigError::new("a binding's id is not a valid identifier"));
        }
        let err = |m: &str| Err(ConfigError::new(format!("binding `{}`: {m}", self.id)));
        for (name, value) in [
            ("provider", &self.provider),
            ("endpoint", &self.endpoint),
            ("model", &self.model),
        ] {
            if value.trim().is_empty() {
                return err(&format!("{name} must not be empty"));
            }
        }
        if let Some(t) = self.temperature
            && !(0.0..=2.0).contains(&t)
        {
            return err("temperature must be between 0 and 2");
        }
        if self
            .budget
            .is_some_and(|b| b.max_requests_per_day == 0 || b.max_tokens_per_day == 0)
        {
            return err("budget limits must be 1 or more");
        }
        if self.timeout_ms == 0 {
            return err("timeout_ms must be 1 or more");
        }
        if let Some(header) = &self.request_id_header {
            let mut bytes = header.bytes();
            let named = header.len() <= 64
                && bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !named {
                return err(
                    "request_id_header must be a header name of 1 to 64 lower-case letters, \
                     digits and hyphens, starting with a letter or a digit",
                );
            }
            if RESERVED_HEADERS.contains(&header.as_str()) {
                return err(
                    "request_id_header must not be a header the request already sets; \
                     name one of the provider's or the gateway's own for a request ID",
                );
            }
        }
        self.destination().map(|_| ())
    }

    /// The header a call carries its ID under and the ID as it is written
    /// there, when the binding names a header and the call has a receipt.
    /// A transport adds exactly this to its request and nothing else of
    /// the call.
    pub fn request_id(&self, call: Option<CallId>) -> Option<(&str, String)> {
        Some((self.request_id_header.as_deref()?, call?.to_string()))
    }

    /// The text of a request's `body` as this binding is sent it. Where the
    /// order of a schema counts, each lists its fields in the order it
    /// requires them, which is the order the instructions show, and after
    /// them any it does not require. Elsewhere they stand by name, as they
    /// always have.
    pub fn body_text(&self, body: &Value) -> String {
        if self.follows_schema_order {
            in_required_order(body)
        } else {
            body.to_string()
        }
    }

    /// What of a reply's `schema` affects what a model says through this
    /// binding: the schema, and the order of its fields where that is
    /// followed and is not their order by name. For a binding's revision.
    pub(crate) fn schema_identity(&self, schema: Value) -> Value {
        let (sent, by_name) = (self.body_text(&schema), schema.to_string());
        if sent == by_name {
            schema
        } else {
            Value::String(sent)
        }
    }

    /// Checks that the binding can be asked for a reply: a reader's, a tool
    /// reader's or a judge's binding must limit what a reply may use.
    pub fn replies(&self) -> Result<(), ConfigError> {
        if self.max_output_tokens == 0 {
            return Err(ConfigError::new(format!(
                "binding `{}`: max_output_tokens must be 1 or more",
                self.id
            )));
        }
        Ok(())
    }

    /// Where a call through this binding sends text: the endpoint's host
    /// in lower case, with its port if it names one, after `signed-in@` if
    /// the binding is signed in to. This is what a scope consents to, so it
    /// is taken from the binding and never written by hand: a binding
    /// pointed somewhere else, or paid for another way, needs consent again.
    pub fn destination(&self) -> Result<String, ConfigError> {
        let err = |m: &str| {
            Err(ConfigError::new(format!(
                "binding `{}`: endpoint {m}",
                self.id
            )))
        };
        let Some((scheme, rest)) = self.endpoint.split_once("://") else {
            return err("must be a URL such as https://api.example.com/v1");
        };
        if !matches!(scheme, "http" | "https") {
            return err("must start with http:// or https://");
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') {
            return err("must not carry a user name or password");
        }
        let host = authority.to_ascii_lowercase();
        let (name, port) = match host.rsplit_once(':') {
            // A bracketed IPv6 address has colons of its own.
            Some((name, port)) if !port.contains(']') => (name, Some(port)),
            _ => (host.as_str(), None),
        };
        let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        let name_ok = !name.is_empty()
            && name.len() <= 253
            && name.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
            });
        if !port_ok || !name_ok {
            return err("must name a host, with a numeric port if any");
        }
        if self.signed_in {
            Ok(format!("{SIGNED_IN_DESTINATION}{host}"))
        } else {
            Ok(host)
        }
    }
}

/// `value` as JSON text in which every schema lists the fields it requires
/// first, in the order of its `required`, and then the others by name. A
/// [`Value`] keeps an object's keys by name and an array's items in place,
/// so `required` is where a schema's order is kept.
fn in_required_order(value: &Value) -> String {
    // It has no key that is not text, so it is always written.
    serde_json::to_string(&InRequiredOrder(value)).unwrap_or_else(|_| value.to_string())
}

struct InRequiredOrder<'a>(&'a Value);

impl Serialize for InRequiredOrder<'_> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(fields) => {
                let required = match fields.get("required") {
                    Some(Value::Array(names)) => names.as_slice(),
                    _ => &[],
                };
                let mut map = to.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    match value {
                        Value::Object(named) if key == "properties" => {
                            map.serialize_entry(key, &Fields { named, required })?;
                        }
                        value => map.serialize_entry(key, &InRequiredOrder(value))?,
                    }
                }
                map.end()
            }
            Value::Array(items) => to.collect_seq(items.iter().map(InRequiredOrder)),
            value => value.serialize(to),
        }
    }
}

/// The fields a schema names, and the names of those it requires.
struct Fields<'a> {
    named: &'a serde_json::Map<String, Value>,
    required: &'a [Value],
}

impl Serialize for Fields<'_> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let place = |name: &str| self.required.iter().position(|r| r.as_str() == Some(name));
        let mut fields: Vec<(&String, &Value)> = self.named.iter().collect();
        fields.sort_by_key(|(name, _)| place(name).unwrap_or(usize::MAX));
        to.collect_map(
            fields
                .into_iter()
                .map(|(n, schema)| (n, InRequiredOrder(schema))),
        )
    }
}

/// One model call: a system instruction, a user message and the JSON
/// Schema the reply must match.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelRequest {
    pub system: String,
    pub user: String,
    /// Where `user` may be cut so that a provider can keep the start of it
    /// from one call to the next: byte offsets into `user`, ascending, each
    /// inside the text and on a character boundary. What stands before the
    /// last of them is expected to open the next call's `user` unchanged,
    /// though it may not, and the earlier ones are where it ended in the
    /// calls before. They change nothing of what is sent: a transport whose
    /// provider keeps prompts cuts the text there and marks the last, and
    /// any other sends `user` whole. Empty where nothing is expected to come
    /// again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stable_cuts: Vec<usize>,
    pub response_schema: serde_json::Value,
    /// Whether the provider is asked to hold the reply to
    /// `response_schema`. The engine checks every reply itself either way.
    /// Held to its schema, a model can leave out what the schema does not
    /// require and pick among choices it would not otherwise make.
    pub enforce_schema: bool,
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Every token of the request, however the provider priced it.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Of `input_tokens`, those the provider read from its prompt cache,
    /// at a fraction of the price. `None` where the reply did not say,
    /// which is not a reply that said none: `Some(0)` is a count the
    /// provider gave.
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    /// Of `input_tokens`, those the provider wrote to its prompt cache, at
    /// a little more than the price. `None` where the reply did not say.
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
}

/// A count that a reply may leave out, summed over the replies of a round
/// or of a run.
///
/// The sum is a number only while every reply counted gave one. A sum of
/// what some replies gave would stand beside counts of every reply's
/// tokens and read as a smaller share of them than there was, so once a
/// reply leaves the count out there is no sum, and what the others gave is
/// not kept. No reply is not a sum of nothing either: a provider that was
/// never heard from said nothing of its cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Reported {
    /// No reply has been counted.
    #[default]
    NoReply,
    /// Every reply counted gave the count: their sum. A provider's own
    /// count is a number from outside, so the sum stops at the largest it
    /// can hold.
    ByAll(u64),
    /// A reply that was counted left the count out.
    NotByAll,
}

impl Reported {
    /// Counts one reply: the count it gave, or that it gave none.
    pub fn count(&mut self, said: Option<u64>) {
        self.add(said.map_or(Self::NotByAll, Self::ByAll));
    }

    /// Counts the replies `other` counted as well.
    pub fn add(&mut self, other: Self) {
        *self = match (*self, other) {
            (Self::NoReply, counted) | (counted, Self::NoReply) => counted,
            (Self::ByAll(sum), Self::ByAll(more)) => Self::ByAll(sum.saturating_add(more)),
            (Self::NotByAll, _) | (_, Self::NotByAll) => Self::NotByAll,
        };
    }

    /// The sum, if every reply counted gave the count and at least one was
    /// counted. `None` is not known, never zero.
    pub fn known(self) -> Option<u64> {
        match self {
            Self::ByAll(sum) => Some(sum),
            Self::NoReply | Self::NotByAll => None,
        }
    }
}

/// Longest problem about a reply, in bytes, that is sent back to a model.
/// A problem quotes what the reply said, which may be long.
pub(crate) const MAX_PROBLEM_BYTES: usize = 300;

/// `problem`, cut at a character boundary to [`MAX_PROBLEM_BYTES`].
pub(crate) fn bounded(mut problem: String) -> String {
    if problem.len() > MAX_PROBLEM_BYTES {
        let mut end = MAX_PROBLEM_BYTES - '…'.len_utf8();
        while !problem.is_char_boundary(end) {
            end -= 1;
        }
        problem.truncate(end);
        problem.push('…');
    }
    problem
}

/// Reads a model's reply as JSON. A reply that gives a key twice could be
/// read two ways, and is refused as any such input is.
pub(crate) fn reply_json(reply: &str) -> Result<serde_json::Value, String> {
    let value =
        serde_json::from_str(reply).map_err(|e| bounded(format!("reply is not JSON: {e}")))?;
    core_memory_contract::json::check(reply, core_memory_contract::json::Integers::Any)
        .map_err(|e| bounded(format!("reply cannot be read one way: {e}")))?;
    Ok(value)
}

/// Why a call produced no response. The engine retries only what is safe
/// to retry, and records calls whose outcome is unknown as in doubt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The provider did not process the request, or said to retry.
    Transient {
        message: String,
        retry_after_ms: Option<u64>,
    },
    /// The request itself is unacceptable: credentials, model, settings.
    Permanent { message: String },
    /// The model declined this request's content. The same chunks in a
    /// smaller batch may succeed.
    Refused { message: String },
    /// The request did not fit the model's context, or the reply was cut
    /// off at the binding's `max_output_tokens`. The same chunks in a
    /// smaller batch may succeed.
    DidNotFit { message: String },
    /// The request may have been processed: a timeout after sending.
    InDoubt { message: String },
    /// The server's certificate was not trusted, so the connection was
    /// refused before any of the request was sent. Every call will fail
    /// alike until an operator changes what the engine trusts.
    Untrusted { message: String },
    /// The binding is signed in to rather than given a key, and its
    /// sign-in cannot be used: it is missing, expired past renewal or
    /// revoked, lacks the permission the call needs, or its owner has not
    /// agreed to the engine calling in the background. The provider did not
    /// process the request. Every call fails alike until the owner signs in
    /// again.
    SignInRequired { message: String },
    /// The plan or account behind the binding has used the allowance it
    /// has for now. Every call fails alike until it is renewed or raised.
    /// `started` is whether the provider had begun its reply when it
    /// stopped: if so, the request may have been processed.
    LimitReached { message: String, started: bool },
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Transient { message, .. } => write!(f, "transient: {message}"),
            TransportError::Permanent { message } => write!(f, "permanent: {message}"),
            TransportError::Refused { message } => write!(f, "refused: {message}"),
            TransportError::DidNotFit { message } => write!(f, "did not fit: {message}"),
            TransportError::InDoubt { message } => write!(f, "in doubt: {message}"),
            TransportError::Untrusted { message } => write!(f, "untrusted: {message}"),
            TransportError::SignInRequired { message } => write!(f, "sign-in required: {message}"),
            TransportError::LimitReached { message, .. } => write!(f, "limit reached: {message}"),
        }
    }
}

/// Sends model requests for a binding. Implementations live in provider
/// adapter crates; tests use [`ScriptedTransport`] or [`FnTransport`].
/// An implementation makes at most one inference per call, with no hidden
/// retries or fallbacks.
///
/// `call` is the ID of the receipt the request was permitted under. It is
/// given beside the request, never in it, so a request built from another
/// cannot carry the other's ID. A transport sends it only as
/// [`BindingConfig::request_id`] says, and never in what the model reads.
pub trait ModelTransport: Send + Sync + fmt::Debug {
    fn send(
        &self,
        binding: &BindingConfig,
        request: &ModelRequest,
        call: Option<CallId>,
    ) -> Result<ModelResponse, TransportError>;
}

/// One embedding call: texts in, one vector for each out, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedRequest {
    pub inputs: Vec<String>,
    /// The length of vector to ask for, where the model can be asked.
    pub dimensions: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmbedResponse {
    /// One vector for each input, in the order of the inputs.
    pub vectors: Vec<Vec<f32>>,
    /// Tokens the provider counted in the inputs. Zero if it did not say.
    pub input_tokens: u64,
}

/// Turns texts into vectors for a binding. Like [`ModelTransport`], an
/// implementation makes at most one request per call, with no hidden
/// retries or fallbacks. `call` is the receipt's ID, as for a model call;
/// a recall query has no receipt and gives none.
pub trait EmbedTransport: Send + Sync + fmt::Debug {
    fn embed(
        &self,
        binding: &BindingConfig,
        request: &EmbedRequest,
        call: Option<CallId>,
    ) -> Result<EmbedResponse, TransportError>;
}

/// Embeds with a function of the request.
pub struct FnEmbedTransport<F>(pub F);

impl<F> fmt::Debug for FnEmbedTransport<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnEmbedTransport")
    }
}

impl<F> EmbedTransport for FnEmbedTransport<F>
where
    F: Fn(&EmbedRequest) -> Result<EmbedResponse, TransportError> + Send + Sync,
{
    fn embed(
        &self,
        _: &BindingConfig,
        request: &EmbedRequest,
        _: Option<CallId>,
    ) -> Result<EmbedResponse, TransportError> {
        (self.0)(request)
    }
}

/// Answers from a queue of canned results, recording every request and
/// the call it was made for.
#[derive(Debug, Default)]
pub struct ScriptedTransport {
    script: Mutex<VecDeque<Result<ModelResponse, TransportError>>>,
    requests: Mutex<Vec<ModelRequest>>,
    calls: Mutex<Vec<Option<CallId>>>,
}

impl ScriptedTransport {
    pub fn new(script: Vec<Result<ModelResponse, TransportError>>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            requests: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// The call each request was made for, in the order of
    /// [`ScriptedTransport::requests`].
    pub fn calls(&self) -> Vec<Option<CallId>> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl ModelTransport for ScriptedTransport {
    fn send(
        &self,
        _: &BindingConfig,
        request: &ModelRequest,
        call: Option<CallId>,
    ) -> Result<ModelResponse, TransportError> {
        if let Ok(mut r) = self.requests.lock() {
            r.push(request.clone());
        }
        if let Ok(mut c) = self.calls.lock() {
            c.push(call);
        }
        self.script
            .lock()
            .ok()
            .and_then(|mut s| s.pop_front())
            .unwrap_or_else(|| {
                Err(TransportError::Permanent {
                    message: "script exhausted".into(),
                })
            })
    }
}

/// Answers with a function of the request.
pub struct FnTransport<F>(pub F);

impl<F> fmt::Debug for FnTransport<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnTransport")
    }
}

impl<F> ModelTransport for FnTransport<F>
where
    F: Fn(&ModelRequest) -> Result<ModelResponse, TransportError> + Send + Sync,
{
    fn send(
        &self,
        _: &BindingConfig,
        request: &ModelRequest,
        _: Option<CallId>,
    ) -> Result<ModelResponse, TransportError> {
        (self.0)(request)
    }
}

/// Checks that a model whose reply is held to the order of `schema` writes
/// its fields as `instructions` show them: in the example they end with,
/// the fields each schema requires stand in the order it requires them.
#[cfg(test)]
pub(crate) fn assert_order_is_shown(schema: &Value, instructions: &str) {
    let example = instructions.rsplit("\n\n").next().unwrap();
    match schema {
        Value::Object(fields) => {
            if let Some(required) = fields.get("required").and_then(Value::as_array) {
                let places: Vec<usize> = required
                    .iter()
                    .map(|name| {
                        let shown = format!("{name}:");
                        example
                            .find(&shown)
                            .unwrap_or_else(|| panic!("{shown} in {example}"))
                    })
                    .collect();
                assert!(places.is_sorted(), "{required:?} in {example}");
            }
            for schema in fields.values() {
                assert_order_is_shown(schema, instructions);
            }
        }
        Value::Array(schemas) => {
            for schema in schemas {
                assert_order_is_shown(schema, instructions);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn held_to_order(follows_schema_order: bool) -> BindingConfig {
        BindingConfig {
            follows_schema_order,
            ..binding("https://api.example.com/v1")
        }
    }

    #[test]
    fn a_schema_is_sent_in_the_order_it_requires_where_that_is_followed() {
        let schema = json!({
            "type": "object",
            "required": ["to", "arrow"],
            "properties": {
                "note": {"type": "string"},
                "arrow": {"enum": ["b", "a"]},
                "about": {"type": "string"},
                "to": {"type": "array", "items": {
                    "anyOf": [{"required": ["z", "y"], "properties": {"y": {}, "z": {}}}],
                }},
            },
        });
        let body = json!({"model": "m", "format": {"schema": schema}});
        let sent = concat!(
            r#"{"format":{"schema":{"properties":{"#,
            r#""to":{"items":{"anyOf":[{"properties":{"z":{},"y":{}},"required":["z","y"]}]},"#,
            r#""type":"array"},"arrow":{"enum":["b","a"]},"about":{"type":"string"},"#,
            r#""note":{"type":"string"}},"required":["to","arrow"],"type":"object"}},"model":"m"}"#,
        );
        assert_eq!(held_to_order(true).body_text(&body), sent);
        assert_eq!(serde_json::from_str::<Value>(sent).unwrap(), body);
        // Where the instructions are what is followed, nothing changes.
        assert_eq!(held_to_order(false).body_text(&body), body.to_string());
    }

    /// Fields may have the names of a schema's own keywords, and what is not
    /// a schema is written as it is.
    #[test]
    fn only_the_order_of_a_schemas_fields_is_changed() {
        let api = held_to_order(true);
        let named = json!({"properties": {
            "required": {"type": "string"}, "properties": {"type": "string"},
        }, "required": ["required", "properties", "absent", 3]});
        assert_eq!(
            api.body_text(&named),
            concat!(
                r#"{"properties":{"required":{"type":"string"},"properties":{"type":"string"}},"#,
                r#""required":["required","properties","absent",3]}"#
            )
        );
        for plain in [
            json!(null),
            json!([1, 2.5, "\u{2028} \"x\"", true, {}]),
            json!({"properties": ["b", "a"], "required": "b"}),
            json!({"properties": {"b": 1, "a": 2}, "required": {"b": 1}}),
        ] {
            assert_eq!(api.body_text(&plain), plain.to_string());
        }
    }

    #[test]
    fn a_revision_covers_the_order_only_where_it_is_followed_and_another() {
        let schema = json!({"properties": {"a": {}, "b": {}}, "required": ["b", "a"]});
        let by_name = json!({"properties": {"a": {}, "b": {}}, "required": ["a", "b"]});
        let [held, free] = [true, false].map(held_to_order);
        assert_ne!(held.schema_identity(schema.clone()), schema);
        assert_eq!(held.schema_identity(by_name.clone()), by_name);
        assert_eq!(free.schema_identity(schema.clone()), schema);
        // It is no setting: a config that names it is refused.
        let named = json!({"id": "a", "provider": "p", "endpoint": "https://api.example.com",
                           "model": "m", "follows_schema_order": true});
        assert!(serde_json::from_value::<BindingConfig>(named).is_err());
    }

    fn binding(endpoint: &str) -> BindingConfig {
        BindingConfig {
            id: "small".into(),
            provider: "openai-compatible".into(),
            endpoint: endpoint.into(),
            model: "a-model".into(),
            temperature: None,
            reasoning_effort: None,
            max_output_tokens: 1024,
            seed: None,
            budget: None,
            timeout_ms: 60_000,
            api_key_env: None,
            credentials_file: None,
            request_id_header: None,
            signed_in: false,
            follows_schema_order: false,
        }
    }

    #[test]
    fn a_call_carries_its_id_only_under_a_header_the_binding_names() {
        let call: CallId = "01234567-89ab-4def-8123-456789abcdef".parse().unwrap();
        let mut b = binding("https://api.example.com/v1");
        assert_eq!(b.request_id(Some(call)), None);
        b.request_id_header = Some("x-client-request-id".into());
        b.validate().unwrap();
        assert_eq!(
            b.request_id(Some(call)),
            Some((
                "x-client-request-id",
                "01234567-89ab-4def-8123-456789abcdef".to_string()
            ))
        );
        // A request with no receipt, such as a recall query, carries none.
        assert_eq!(b.request_id(None), None);

        // The header is operational: naming one changes no decision's
        // identity.
        let named = serde_json::to_value(b.identity()).unwrap();
        b.request_id_header = None;
        assert_eq!(named, serde_json::to_value(b.identity()).unwrap());

        for bad in [
            "",
            "X-Client-Request-Id",
            "x client",
            "-x",
            "x_request_id",
            "x-request-id\r\nauthorization",
            &"x".repeat(65),
        ] {
            b.request_id_header = Some(bad.into());
            let e = b.validate().unwrap_err().to_string();
            assert!(
                e.contains("request_id_header must be a header name"),
                "{bad}: {e}"
            );
        }
        for reserved in [
            "authorization",
            "x-api-key",
            "content-type",
            "host",
            "cookie",
        ] {
            b.request_id_header = Some(reserved.into());
            let e = b.validate().unwrap_err().to_string();
            assert!(e.contains("already sets"), "{reserved}: {e}");
        }
    }

    #[test]
    fn a_count_no_reply_gave_is_not_known_and_one_of_zero_is_zero() {
        let said = |counts: &[Option<u64>]| {
            let mut sum = Reported::default();
            for count in counts {
                sum.count(*count);
            }
            sum
        };
        // No reply said anything, so nothing is known.
        assert_eq!(said(&[]), Reported::NoReply);
        assert_eq!(said(&[]).known(), None);
        // A reply that said none read from the cache is a count of zero.
        assert_eq!(said(&[Some(0)]).known(), Some(0));
        assert_eq!(said(&[Some(0), Some(0)]).known(), Some(0));
        assert_eq!(said(&[Some(20), Some(0), Some(5)]).known(), Some(25));
        // A reply that left the count out is not one that said zero.
        assert_eq!(said(&[None]).known(), None);
        // Once one reply leaves it out there is no sum, whichever came
        // first and whatever comes after.
        for mixed in [
            &[Some(20), None][..],
            &[None, Some(20)],
            &[Some(20), None, Some(5)],
            &[Some(0), None],
        ] {
            assert_eq!(said(mixed), Reported::NotByAll, "{mixed:?}");
            assert_eq!(said(mixed).known(), None, "{mixed:?}");
        }
        // A provider's count is a number from outside.
        assert_eq!(said(&[Some(u64::MAX), Some(1)]).known(), Some(u64::MAX));
    }

    #[test]
    fn sums_of_rounds_add_as_their_replies_would() {
        let add = |a: Reported, b: Reported| {
            let (mut ab, mut ba) = (a, b);
            ab.add(b);
            ba.add(a);
            // The order the rounds ended in changes nothing.
            assert_eq!(ab, ba, "{a:?} {b:?}");
            ab
        };
        use Reported::{ByAll, NoReply, NotByAll};
        // A round with no reply takes nothing from a sum and adds nothing.
        assert_eq!(add(NoReply, NoReply), NoReply);
        assert_eq!(add(NoReply, ByAll(7)), ByAll(7));
        assert_eq!(add(NoReply, NotByAll), NotByAll);
        assert_eq!(add(ByAll(7), ByAll(0)), ByAll(7));
        assert_eq!(add(ByAll(7), NotByAll), NotByAll);
        assert_eq!(add(NotByAll, NotByAll), NotByAll);
        assert_eq!(add(ByAll(u64::MAX), ByAll(u64::MAX)), ByAll(u64::MAX));
    }

    #[test]
    fn usage_without_cache_counts_reads_as_not_said() {
        // What a transport of another build, or a recorded reply, may give.
        let usage: Usage =
            serde_json::from_value(serde_json::json!({"input_tokens": 9, "output_tokens": 2}))
                .unwrap();
        assert_eq!(
            (usage.cache_read_tokens, usage.cache_write_tokens),
            (None, None)
        );
        assert_eq!(
            usage,
            Usage {
                input_tokens: 9,
                output_tokens: 2,
                ..Usage::default()
            }
        );
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "input_tokens": 9, "output_tokens": 2,
            "cache_read_tokens": 0, "cache_write_tokens": null,
        }))
        .unwrap();
        assert_eq!(
            (usage.cache_read_tokens, usage.cache_write_tokens),
            (Some(0), None)
        );
        // Written out, a count that was not said is null and one of zero
        // is zero.
        assert_eq!(
            serde_json::to_value(usage).unwrap(),
            serde_json::json!({
                "input_tokens": 9, "output_tokens": 2,
                "cache_read_tokens": 0, "cache_write_tokens": null,
            })
        );
    }

    #[test]
    fn a_signed_in_binding_is_a_destination_of_its_own() {
        let mut b = binding("https://API.OpenAI.com/v1");
        assert_eq!(b.destination().unwrap(), "api.openai.com");
        b.signed_in = true;
        assert_eq!(b.destination().unwrap(), "signed-in@api.openai.com");
        b.validate().unwrap();
        // A config cannot say it: whatever builds the binding does.
        let written: Result<BindingConfig, _> = serde_json::from_value(serde_json::json!({
            "id": "plan", "provider": "p", "endpoint": "https://api.openai.com/v1",
            "model": "m", "max_output_tokens": 1, "signed_in": true,
        }));
        assert!(written.is_err());
        // A signed-in binding still needs a sound endpoint.
        b.endpoint = "https://user:secret@api.openai.com/v1".into();
        assert!(b.destination().is_err());
    }

    #[test]
    fn the_destination_is_the_endpoints_host_and_port() {
        for (endpoint, destination) in [
            ("https://api.anthropic.com", "api.anthropic.com"),
            ("https://API.OpenAI.com/v1", "api.openai.com"),
            ("http://127.0.0.1:11434/v1", "127.0.0.1:11434"),
            ("http://localhost:8000", "localhost:8000"),
            ("http://[::1]:8000/v1", "[::1]:8000"),
            ("https://models.internal:443/v1?x=1", "models.internal:443"),
        ] {
            let b = binding(endpoint);
            assert_eq!(b.destination().unwrap(), destination, "{endpoint}");
            b.validate().unwrap();
        }
    }

    #[test]
    fn an_endpoint_that_names_no_host_is_refused() {
        for endpoint in [
            "api.anthropic.com",
            "ftp://example.com",
            "https://",
            "https://user:secret@example.com/v1",
            "https://example.com:port/v1",
            "https://exa mple.com",
        ] {
            let err = binding(endpoint).validate().unwrap_err().to_string();
            assert!(err.contains("endpoint"), "{endpoint}: {err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }
}
