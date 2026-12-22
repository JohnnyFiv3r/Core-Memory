//! Anthropic Messages API transport (raw HTTP; Rust has no official SDK).
//!
//! One call is one `POST /v1/messages` with API version `2026-10-21`. The
//! reply is constrained to the request's JSON Schema with
//! `output_config.format`, and the binding's `reasoning_effort` becomes
//! `output_config.effort`, or with `none` turns thinking off at effort
//! `low`. Sampling parameters are not sent: that API
//! version rejects them. Server-side refusal fallbacks are not enabled,
//! because a decision must come from the model its binding pins (MOD-02).
//!
//! The API takes a subset of JSON Schema for a reply, and answers 400 to a
//! schema that bounds a number, the length of a string or the size of an
//! array. Those bounds are left out of what is sent, as the official SDKs
//! do. Nothing is lost by that: the engine checks every reply itself.

use std::fmt;
use std::time::Duration;

use core_memory_core::model::{
    BindingConfig, CallId, ModelRequest, ModelResponse, ModelTransport, TransportError, Usage,
};
use core_memory_model_http::{ClientError, HttpClient, parse_body, status_error};
use serde_json::{Value, json};

/// The `anthropic-version` header this adapter speaks.
pub const API_VERSION: &str = "2026-10-21";
pub const DEFAULT_ENDPOINT: &str = "https://api.anthropic.com";
/// The provider name bindings use for this adapter.
pub const PROVIDER: &str = "anthropic";
/// The API writes a reply's fields in the order its schema lists them, so a
/// binding of this provider is marked `follows_schema_order`.
pub const FOLLOWS_SCHEMA_ORDER: bool = true;

/// `none` is not an effort the API knows: it turns thinking off, which the
/// API takes at effort `low`, and only from some models.
const EFFORT_LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
/// Models whose thinking cannot be turned off: the API answers 400 to a
/// request that tries. Claude Haiku 5.5 and Claude Opus 5 can.
const THINKING_ALWAYS_ON: [&str; 4] = [
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-fable-",
    "claude-mythos-",
];

pub struct AnthropicTransport {
    client: HttpClient,
    api_key: String,
}

impl fmt::Debug for AnthropicTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicTransport").finish_non_exhaustive()
    }
}

impl AnthropicTransport {
    pub fn new(api_key: impl Into<String>, timeout: Duration) -> Self {
        Self::with_client(api_key, HttpClient::new(timeout))
    }

    /// A transport that sends through `client`, such as one that trusts a
    /// private certificate authority.
    pub fn with_client(api_key: impl Into<String>, client: HttpClient) -> Self {
        Self {
            client,
            api_key: api_key.into(),
        }
    }

    /// Checks that `binding` can be sent through this adapter. Call it at
    /// startup so a bad binding stops the engine instead of failing later.
    pub fn check_binding(binding: &BindingConfig) -> Result<(), String> {
        let id = &binding.id;
        if binding.provider != PROVIDER {
            return Err(format!(
                "binding `{id}` is for provider `{}`, not `{PROVIDER}`",
                binding.provider
            ));
        }
        if binding.temperature.is_some() {
            return Err(format!(
                "binding `{id}`: the Messages API ({API_VERSION}) rejects temperature; remove it"
            ));
        }
        if binding.seed.is_some() {
            return Err(format!(
                "binding `{id}`: the Messages API has no seed parameter; remove it"
            ));
        }
        if let Some(effort) = &binding.reasoning_effort
            && !EFFORT_LEVELS.contains(&effort.as_str())
        {
            return Err(format!(
                "binding `{id}`: reasoning_effort must be one of {}",
                EFFORT_LEVELS.join(", ")
            ));
        }
        if binding.reasoning_effort.as_deref() == Some("none")
            && THINKING_ALWAYS_ON
                .iter()
                .any(|model| binding.model.starts_with(model))
        {
            return Err(format!(
                "binding `{id}`: {} always thinks; set reasoning_effort to low or higher instead of none",
                binding.model
            ));
        }
        if !(binding.endpoint.starts_with("https://") || binding.endpoint.starts_with("http://")) {
            return Err(format!("binding `{id}`: endpoint must be an http(s) URL"));
        }
        Ok(())
    }

    /// The request body for one call.
    pub fn body(binding: &BindingConfig, request: &ModelRequest) -> Value {
        let mut output_config = serde_json::Map::new();
        if request.enforce_schema {
            output_config.insert(
                "format".into(),
                json!({"type": "json_schema", "schema": sendable(&request.response_schema)}),
            );
        }
        let thinking_off = binding.reasoning_effort.as_deref() == Some("none");
        if let Some(effort) = &binding.reasoning_effort {
            let effort = if thinking_off { "low" } else { effort.as_str() };
            output_config.insert("effort".into(), json!(effort));
        }
        // The instructions are the same for every call of a reader or a
        // judge, and come first, so the provider may keep them in its
        // prompt cache and charge a fraction of the price for them the next
        // time. A prompt too short to cache is sent the same way, and is
        // not cached.
        let mut body = json!({
            "model": binding.model,
            "max_tokens": request.max_output_tokens,
            "system": [{
                "type": "text",
                "text": request.system,
                "cache_control": {"type": "ephemeral"},
            }],
            "messages": [{"role": "user", "content": user_content(request)}],
        });
        if !output_config.is_empty() {
            body["output_config"] = Value::Object(output_config);
        }
        if thinking_off {
            body["thinking"] = json!({"type": "disabled"});
        }
        body
    }
}

/// The user message: its text whole, or the same text in pieces where the
/// request says the start of it will come again. The pieces end at the
/// request's cuts and the last of them is marked, so the provider keeps
/// what it has read up to there and charges a fraction for it the next
/// time. It finds what it kept only at a piece's end, a bounded number of
/// pieces back, which is why the earlier cuts are made too. A cut that
/// cannot be made, out of order, outside the text or inside a character,
/// is left out: the text is sent in full either way.
fn user_content(request: &ModelRequest) -> Value {
    let text = request.user.as_str();
    let mut pieces = Vec::new();
    let mut from = 0;
    for &cut in &request.stable_cuts {
        if cut <= from || cut >= text.len() || !text.is_char_boundary(cut) {
            continue;
        }
        pieces.push(json!({"type": "text", "text": &text[from..cut]}));
        from = cut;
    }
    let Some(last) = pieces.last_mut() else {
        return json!(text);
    };
    last["cache_control"] = json!({"type": "ephemeral"});
    pieces.push(json!({"type": "text", "text": &text[from..]}));
    Value::Array(pieces)
}

/// Keywords the API's structured outputs do not take: bounds on a number,
/// on the length of a string and on the size of an array.
const UNSENDABLE: [&str; 10] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "uniqueItems",
];

/// `schema` without the keywords the API refuses. Only keywords are
/// removed: a property that happens to be named `maximum` stays.
fn sendable(schema: &Value) -> Value {
    let Value::Object(fields) = schema else {
        return schema.clone();
    };
    let mut kept = serde_json::Map::new();
    for (keyword, value) in fields {
        if UNSENDABLE.contains(&keyword.as_str()) {
            continue;
        }
        let value = match (keyword.as_str(), value) {
            // Maps from a name to a schema. The names are not keywords.
            ("properties" | "$defs" | "definitions", Value::Object(named)) => Value::Object(
                named
                    .iter()
                    .map(|(name, schema)| (name.clone(), sendable(schema)))
                    .collect(),
            ),
            // One schema, or a list of schemas.
            ("items" | "not", schema) => sendable(schema),
            ("anyOf" | "allOf" | "oneOf" | "prefixItems", Value::Array(schemas)) => {
                Value::Array(schemas.iter().map(sendable).collect())
            }
            // Values, not schemas: an enum may list any JSON value.
            (_, value) => value.clone(),
        };
        kept.insert(keyword.clone(), value);
    }
    Value::Object(kept)
}

/// The error reply for a prompt longer than the model's context window: a
/// 400 `invalid_request_error` whose message starts "prompt is too long".
/// A smaller batch may fit. Requests over the size limit come back as 413,
/// which the shared client already treats the same way; every other error
/// keeps its status mapping.
fn too_long(status: u16, body: &Value) -> Option<ClientError> {
    let error = &body["error"];
    (status == 400
        && error["type"] == "invalid_request_error"
        && error["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("prompt is too long")))
    .then_some(ClientError::DidNotFit)
}

impl ModelTransport for AnthropicTransport {
    fn send(
        &self,
        binding: &BindingConfig,
        request: &ModelRequest,
        call: Option<CallId>,
    ) -> Result<ModelResponse, TransportError> {
        Self::check_binding(binding).map_err(|message| TransportError::Permanent { message })?;
        let url = format!("{}/v1/messages", binding.endpoint.trim_end_matches('/'));
        // The call's own ID, under the header the binding names. The
        // Messages API keeps no record by an ID a client sends, so this is
        // of use where the endpoint is a gateway that does.
        let request_id = binding.request_id(call);
        let headers: Vec<(&str, &str)> = [
            ("x-api-key", self.api_key.as_str()),
            ("anthropic-version", API_VERSION),
        ]
        .into_iter()
        .chain(request_id.iter().map(|(name, id)| (*name, id.as_str())))
        .collect();
        let reply = self.client.post_json_text(
            &url,
            &headers,
            &binding.body_text(&Self::body(binding, request)),
        )?;
        if !(200..300).contains(&reply.status) {
            return Err(status_error(PROVIDER, &reply, too_long));
        }
        let body = parse_body(PROVIDER, &reply)?;
        match body["stop_reason"].as_str() {
            Some("refusal") => {
                return Err(TransportError::Refused {
                    message: format!(
                        "anthropic declined the request (refusal, category {})",
                        body["stop_details"]["category"]
                    ),
                });
            }
            Some("max_tokens" | "model_context_window_exceeded") => {
                return Err(TransportError::DidNotFit {
                    message: format!(
                        "the reply was cut off ({}); raise the binding's max_output_tokens",
                        body["stop_reason"]
                    ),
                });
            }
            _ => {}
        }
        // Thinking blocks come first; the answer is in the text blocks.
        let text: String = body["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        Ok(ModelResponse {
            text,
            usage: usage(&body["usage"]),
        })
    }
}

/// What a reply's `usage` says the call used.
///
/// The API counts what a call read from and wrote to the prompt cache apart
/// from `input_tokens`, so the three together are every token of the
/// request. A reply that leaves a cache count out, as one that came through
/// a gateway may, has not said none: the count is not known, and adds
/// nothing to the input tokens the reply did give. A zero it gives is a
/// count.
fn usage(usage: &Value) -> Usage {
    let count = |field: &str| usage[field].as_u64();
    let (read, written) = (
        count("cache_read_input_tokens"),
        count("cache_creation_input_tokens"),
    );
    Usage {
        input_tokens: count("input_tokens")
            .unwrap_or(0)
            .saturating_add(read.unwrap_or(0))
            .saturating_add(written.unwrap_or(0)),
        output_tokens: count("output_tokens").unwrap_or(0),
        cache_read_tokens: read,
        cache_write_tokens: written,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_memory_model_http::testing::serve_once;

    fn binding(endpoint: &str) -> BindingConfig {
        serde_json::from_value(json!({
            "id": "classifier",
            "provider": "anthropic",
            "endpoint": endpoint,
            "model": "claude-opus-5-5",
            "reasoning_effort": "low",
            "max_output_tokens": 4096
        }))
        .unwrap()
    }

    fn request() -> ModelRequest {
        ModelRequest {
            system: "classify".into(),
            user: "{\"chunks\": []}".into(),
            stable_cuts: Vec::new(),
            response_schema: json!({"type": "object", "additionalProperties": false, "properties": {}}),
            enforce_schema: true,
            max_output_tokens: 4096,
        }
    }

    #[test]
    fn sends_a_messages_request_and_reads_the_text_block() {
        let (url, server) = serve_once(
            200,
            &[("content-type", "application/json")],
            r#"{"content": [{"type": "thinking", "thinking": ""}, {"type": "text", "text": "{\"items\": []}"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 20,
                          "cache_creation_input_tokens": 5, "output_tokens": 7}}"#,
        );
        let transport = AnthropicTransport::new("sk-test", Duration::from_secs(5));
        let response = transport.send(&binding(&url), &request(), None).unwrap();
        assert_eq!(response.text, "{\"items\": []}");
        // Every input token, and of them those read from and written to the
        // provider's cache.
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 125,
                output_tokens: 7,
                cache_read_tokens: Some(20),
                cache_write_tokens: Some(5),
            }
        );

        let received = server.join().unwrap();
        assert_eq!(received.request_line, "POST /v1/messages HTTP/1.1");
        assert_eq!(received.header("x-api-key"), Some("sk-test"));
        assert_eq!(received.header("anthropic-version"), Some(API_VERSION));
        let sent: Value = serde_json::from_str(&received.body).unwrap();
        assert_eq!(sent["model"], "claude-opus-5-5");
        assert_eq!(sent["output_config"]["effort"], "low");
        assert_eq!(sent["output_config"]["format"]["type"], "json_schema");
        assert_eq!(sent["messages"][0]["role"], "user");
        // The instructions may be cached: they are the same for every call.
        assert_eq!(
            sent["system"],
            json!([{"type": "text", "text": "classify", "cache_control": {"type": "ephemeral"}}])
        );
        assert!(sent.get("temperature").is_none());
        assert!(sent.get("fallbacks").is_none());
    }

    /// The usage of a reply whose `usage` is `said`, as a call returns it.
    fn usage_of(said: &Value) -> Usage {
        let body = json!({
            "content": [{"type": "text", "text": "{\"items\": []}"}],
            "stop_reason": "end_turn",
            "usage": said,
        });
        let (url, _server) = serve_once(
            200,
            &[("content-type", "application/json")],
            &body.to_string(),
        );
        AnthropicTransport::new("sk-test", Duration::from_secs(5))
            .send(&binding(&url), &request(), None)
            .unwrap()
            .usage
    }

    #[test]
    fn a_reply_that_counts_its_cache_tokens_gives_those_counts() {
        let usage = usage_of(&json!({
            "input_tokens": 100, "output_tokens": 7,
            "cache_read_input_tokens": 20, "cache_creation_input_tokens": 5,
        }));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 125,
                output_tokens: 7,
                cache_read_tokens: Some(20),
                cache_write_tokens: Some(5),
            }
        );
    }

    #[test]
    fn a_reply_whose_cache_counts_are_zero_gives_counts_of_zero() {
        let usage = usage_of(&json!({
            "input_tokens": 100, "output_tokens": 7,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
        }));
        // The provider said none, which is a count.
        assert_eq!(
            usage,
            Usage {
                input_tokens: 100,
                output_tokens: 7,
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
            }
        );
    }

    #[test]
    fn a_reply_without_cache_counts_gives_none() {
        // Neither count, as a gateway that speaks this API may leave them.
        let usage = usage_of(&json!({"input_tokens": 100, "output_tokens": 7}));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 100,
                output_tokens: 7,
                cache_read_tokens: None,
                cache_write_tokens: None,
            }
        );
        // Each is known by itself: one a reply gives is counted, in the
        // input tokens too, and the other stays unknown.
        let usage = usage_of(&json!({
            "input_tokens": 100, "output_tokens": 7, "cache_read_input_tokens": 20,
        }));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 120,
                output_tokens: 7,
                cache_read_tokens: Some(20),
                cache_write_tokens: None,
            }
        );
        let usage = usage_of(&json!({
            "input_tokens": 100, "output_tokens": 7, "cache_creation_input_tokens": 0,
        }));
        assert_eq!(
            (usage.cache_read_tokens, usage.cache_write_tokens),
            (None, Some(0))
        );
        // What is there and is not a count is not one.
        for not_a_count in [json!(null), json!(-1), json!("20"), json!(1.5)] {
            let usage = usage_of(&json!({
                "input_tokens": 100, "output_tokens": 7,
                "cache_read_input_tokens": not_a_count,
                "cache_creation_input_tokens": not_a_count,
            }));
            assert_eq!(
                (usage.cache_read_tokens, usage.cache_write_tokens),
                (None, None),
                "{not_a_count}"
            );
            assert_eq!(usage.input_tokens, 100, "{not_a_count}");
        }
        // A reply with no usage at all.
        assert_eq!(usage_of(&Value::Null), Usage::default());
    }

    #[test]
    fn text_that_comes_again_is_cut_and_its_end_is_marked() {
        let mut request = request();
        request.user = "one,\ntwo,\nthree,\nnew".into();
        request.stable_cuts = vec![5, 10];
        let body = AnthropicTransport::body(&binding("http://127.0.0.1:1"), &request);
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": "one,\n"},
                {"type": "text", "text": "two,\n", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "three,\nnew"},
            ])
        );
        // The pieces are the text, whole and in order.
        let sent: String = body["messages"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|piece| piece["text"].as_str().unwrap())
            .collect();
        assert_eq!(sent, request.user);
    }

    #[test]
    fn a_cut_that_cannot_be_made_is_left_out() {
        let mut request = request();
        request.user = "é,\nnew".into();
        // Inside a character, out of order, at the end and past it.
        request.stable_cuts = vec![1, 4, 3, 7, 99];
        let body = AnthropicTransport::body(&binding("http://127.0.0.1:1"), &request);
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": "é,\n", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "new"},
            ])
        );
        request.stable_cuts = vec![0, 99];
        let body = AnthropicTransport::body(&binding("http://127.0.0.1:1"), &request);
        assert_eq!(body["messages"][0]["content"], json!("é,\nnew"));
    }

    #[test]
    fn effort_none_turns_thinking_off() {
        let mut quiet = binding("https://api.anthropic.com");
        quiet.model = "claude-haiku-5-5".into();
        quiet.reasoning_effort = Some("none".into());
        AnthropicTransport::check_binding(&quiet).unwrap();
        let sent = AnthropicTransport::body(&quiet, &request());
        assert_eq!(sent["thinking"], json!({"type": "disabled"}));
        assert_eq!(sent["output_config"]["effort"], "low");
        // A model that always thinks is refused before any call.
        let mut always = quiet.clone();
        always.model = "claude-opus-5-5".into();
        let refused = AnthropicTransport::check_binding(&always).unwrap_err();
        assert!(refused.contains("always thinks"), "{refused}");
        // Any other effort leaves thinking to the model.
        let sent = AnthropicTransport::body(&binding("https://api.anthropic.com"), &request());
        assert!(sent.get("thinking").is_none());
        assert_eq!(sent["output_config"]["effort"], "low");
    }

    /// A model writes the fields of its reply in the order of the schema,
    /// so that has to be the order they are asked for in.
    #[test]
    fn a_reply_is_asked_for_in_the_order_its_schema_requires() {
        let (url, server) = serve_once(
            200,
            &[],
            r#"{"content": [{"type": "text", "text": "{}"}], "stop_reason": "end_turn",
                "usage": {"input_tokens": 1, "output_tokens": 1}}"#,
        );
        let request = ModelRequest {
            response_schema: json!({
                "type": "object",
                "required": ["to", "arrow"],
                "properties": {"arrow": {"type": "string"}, "to": {"type": "string"}},
            }),
            ..request()
        };
        let marked = BindingConfig {
            follows_schema_order: FOLLOWS_SCHEMA_ORDER,
            ..binding(&url)
        };
        AnthropicTransport::new("sk-test", Duration::from_secs(5))
            .send(&marked, &request, None)
            .unwrap();
        let sent = server.join().unwrap().body;
        assert!(
            sent.contains(r#""properties":{"to":{"type":"string"},"arrow":{"type":"string"}}"#),
            "{sent}"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&sent).unwrap(),
            AnthropicTransport::body(&marked, &request)
        );
    }

    #[test]
    fn bounds_the_api_does_not_take_are_left_out_of_the_schema() {
        let mut request = request();
        request.response_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action", "items"],
            "properties": {
                "action": {"type": "string", "minLength": 1, "maxLength": 120},
                // A property with a keyword's name is a property.
                "maximum": {"type": "integer", "minimum": 1, "maximum": 9},
                "status": {"type": "string", "enum": ["minimum", "maxLength"]},
                "items": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "items": {
                        "anyOf": [
                            {"type": "string", "minLength": 1},
                            {"type": "object", "additionalProperties": false,
                             "properties": {"n": {"type": "number", "multipleOf": 2}}},
                        ],
                    },
                },
            },
        });
        let sent = AnthropicTransport::body(&binding("https://api.anthropic.com"), &request);
        assert_eq!(
            sent["output_config"]["format"]["schema"],
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "items"],
                "properties": {
                    "action": {"type": "string"},
                    "maximum": {"type": "integer"},
                    "status": {"type": "string", "enum": ["minimum", "maxLength"]},
                    "items": {
                        "type": "array",
                        "items": {
                            "anyOf": [
                                {"type": "string"},
                                {"type": "object", "additionalProperties": false,
                                 "properties": {"n": {"type": "number"}}},
                            ],
                        },
                    },
                },
            })
        );
        // The request itself is not changed: its schema is what the
        // binding's revision was computed from.
        assert_eq!(
            request.response_schema["properties"]["action"]["maxLength"],
            120
        );
    }

    #[test]
    fn overload_is_transient_with_retry_after() {
        let (url, _server) = serve_once(529, &[("retry-after", "7")], r#"{"type": "error"}"#);
        let transport = AnthropicTransport::new("sk-test", Duration::from_secs(5));
        let err = transport
            .send(&binding(&url), &request(), None)
            .unwrap_err();
        assert!(
            matches!(
                err,
                TransportError::Transient {
                    retry_after_ms: Some(7000),
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn the_reply_shape_is_held_only_when_the_request_asks() {
        let api = binding("https://api.anthropic.com");
        let held = AnthropicTransport::body(&api, &request());
        assert_eq!(held["output_config"]["format"]["type"], "json_schema");
        let free = ModelRequest {
            enforce_schema: false,
            ..request()
        };
        assert_eq!(
            AnthropicTransport::body(&api, &free)["output_config"],
            json!({"effort": "low"})
        );
        let no_effort = BindingConfig {
            reasoning_effort: None,
            ..api
        };
        let sent = AnthropicTransport::body(&no_effort, &free);
        assert!(sent.get("output_config").is_none(), "{sent}");
    }

    #[test]
    fn refusals_and_truncation_are_not_types() {
        let (url, _s) = serve_once(
            200,
            &[],
            r#"{"content": [], "stop_reason": "refusal", "stop_details": {"category": "cyber"}}"#,
        );
        let transport = AnthropicTransport::new("sk-test", Duration::from_secs(5));
        let err = transport
            .send(&binding(&url), &request(), None)
            .unwrap_err();
        assert!(
            matches!(&err, TransportError::Refused { message } if message.contains("declined")),
            "{err:?}"
        );

        let (url, _s) = serve_once(
            200,
            &[],
            r#"{"content": [{"type": "text", "text": "{\"it"}], "stop_reason": "max_tokens"}"#,
        );
        let err = transport
            .send(&binding(&url), &request(), None)
            .unwrap_err();
        assert!(
            matches!(&err, TransportError::DidNotFit { message } if message.contains("max_output_tokens"))
        );
    }

    #[test]
    fn a_prompt_too_long_for_the_context_window_did_not_fit() {
        let transport = AnthropicTransport::new("sk-test", Duration::from_secs(5));
        let (url, _s) = serve_once(
            400,
            &[],
            r#"{"type": "error", "error": {"type": "invalid_request_error",
                "message": "prompt is too long: 215000 tokens > 200000 maximum"},
                "request_id": "req_1"}"#,
        );
        let err = transport
            .send(&binding(&url), &request(), None)
            .unwrap_err();
        assert!(
            matches!(&err, TransportError::DidNotFit { message } if message.contains("prompt is too long")),
            "{err:?}"
        );

        // Any other invalid request is not something a smaller batch fixes.
        let (url, _s) = serve_once(
            400,
            &[],
            r#"{"type": "error", "error": {"type": "invalid_request_error",
                "message": "max_tokens: Field required"}}"#,
        );
        let err = transport
            .send(&binding(&url), &request(), None)
            .unwrap_err();
        assert!(matches!(err, TransportError::Permanent { .. }), "{err:?}");
    }

    #[test]
    fn bindings_with_sampling_parameters_are_refused() {
        let mut b = binding("https://api.anthropic.com");
        assert!(AnthropicTransport::check_binding(&b).is_ok());
        b.temperature = Some(0.0);
        assert!(
            AnthropicTransport::check_binding(&b)
                .unwrap_err()
                .contains("temperature")
        );
        let mut b = binding("https://api.anthropic.com");
        b.reasoning_effort = Some("extreme".into());
        assert!(AnthropicTransport::check_binding(&b).is_err());
    }

    #[test]
    fn debug_output_hides_the_key() {
        let transport = AnthropicTransport::new("sk-secret", Duration::from_secs(5));
        assert!(!format!("{transport:?}").contains("sk-secret"));
    }

    #[test]
    fn a_call_carries_its_id_under_the_header_its_binding_names_and_nowhere_else() {
        // Anthropic keeps no record a caller can search by an ID of its
        // own. A gateway in front of it may, under a header of its own.
        let call: CallId = "0f5b7a52-9a55-4d0c-8a0c-2f6f6f1f3c11".parse().unwrap();
        let transport = AnthropicTransport::new("sk-test", Duration::from_secs(5));
        let sent = |named: bool, call: Option<CallId>| {
            let (url, server) = serve_once(
                200,
                &[("content-type", "application/json")],
                r#"{"content": [{"type": "text", "text": "{\"items\": []}"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 100, "output_tokens": 7}}"#,
            );
            let mut binding = binding(&url);
            if named {
                binding.request_id_header = Some("x-gateway-request-id".into());
            }
            transport.send(&binding, &request(), call).unwrap();
            server.join().unwrap()
        };
        let received = sent(true, Some(call));
        assert_eq!(
            received.header("x-gateway-request-id"),
            Some(call.to_string().as_str())
        );
        assert_eq!(received.header("x-api-key"), Some("sk-test"));
        assert_eq!(received.header("anthropic-version"), Some(API_VERSION));
        assert!(!received.body.contains(&call.to_string()));
        for received in [sent(false, Some(call)), sent(true, None)] {
            assert_eq!(received.header("x-gateway-request-id"), None);
        }
    }
}
