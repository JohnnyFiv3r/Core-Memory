//! OpenAI-compatible transports: OpenAI, and servers that speak its API
//! (Ollama, vLLM, OpenRouter, LM Studio). Chat completions here, and
//! embeddings in [`OpenAiEmbedTransport`].
//!
//! One call is one `POST {endpoint}/chat/completions` with the request's
//! JSON Schema as `response_format`. Provider `openai` sends
//! `max_completion_tokens`; `openai-compatible` sends `max_tokens`, which
//! most compatible servers expect.

mod embeddings;

use std::fmt;
use std::time::Duration;

use core_memory_core::model::{
    BindingConfig, CallId, ModelRequest, ModelResponse, ModelTransport, TransportError, Usage,
};
use core_memory_model_http::{ClientError, HttpClient, parse_body, status_error};
use serde_json::{Value, json};

pub use embeddings::OpenAiEmbedTransport;

/// Which flavour of the API a binding speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// `provider = "openai"`.
    OpenAi,
    /// `provider = "openai-compatible"`.
    Compatible,
}

impl Dialect {
    pub fn for_provider(provider: &str) -> Option<Self> {
        match provider {
            "openai" => Some(Dialect::OpenAi),
            "openai-compatible" => Some(Dialect::Compatible),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Dialect::OpenAi => "openai",
            Dialect::Compatible => "openai-compatible",
        }
    }
}

pub struct OpenAiTransport {
    client: HttpClient,
    dialect: Dialect,
    api_key: Option<String>,
}

impl fmt::Debug for OpenAiTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiTransport")
            .field("dialect", &self.dialect)
            .finish_non_exhaustive()
    }
}

impl OpenAiTransport {
    /// `api_key` may be absent for local servers that need none.
    pub fn new(dialect: Dialect, api_key: Option<String>, timeout: Duration) -> Self {
        Self::with_client(dialect, api_key, HttpClient::new(timeout))
    }

    /// A transport that sends through `client`, such as one that trusts a
    /// private certificate authority.
    pub fn with_client(dialect: Dialect, api_key: Option<String>, client: HttpClient) -> Self {
        Self {
            client,
            dialect,
            api_key,
        }
    }

    pub fn check_binding(binding: &BindingConfig) -> Result<(), String> {
        let id = &binding.id;
        if Dialect::for_provider(&binding.provider).is_none() {
            return Err(format!(
                "binding `{id}` is for provider `{}`, not `openai` or `openai-compatible`",
                binding.provider
            ));
        }
        if !(binding.endpoint.starts_with("https://") || binding.endpoint.starts_with("http://")) {
            return Err(format!("binding `{id}`: endpoint must be an http(s) URL"));
        }
        Ok(())
    }

    pub fn body(&self, binding: &BindingConfig, request: &ModelRequest) -> Value {
        let mut body = json!({
            "model": binding.model,
            "messages": [
                {"role": "system", "content": request.system},
                {"role": "user", "content": request.user},
            ],
        });
        if request.enforce_schema {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "core_memory_classification",
                    "schema": request.response_schema,
                    "strict": false,
                },
            });
        }
        let max_field = match self.dialect {
            Dialect::OpenAi => "max_completion_tokens",
            Dialect::Compatible => "max_tokens",
        };
        body[max_field] = json!(request.max_output_tokens);
        if let Some(t) = binding.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(seed) = binding.seed {
            body["seed"] = json!(seed);
        }
        if let Some(effort) = &binding.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }
}

/// The error replies that mean a smaller batch may succeed: a 400 whose
/// `error.code` is `context_length_exceeded` (the messages exceed the
/// model's context window) or `content_filter` (Azure OpenAI's filter
/// declined the prompt). Every other error keeps its status mapping.
fn declined_or_too_long(status: u16, body: &Value) -> Option<ClientError> {
    if status != 400 {
        return None;
    }
    match body["error"]["code"].as_str() {
        Some("context_length_exceeded") => Some(ClientError::DidNotFit),
        Some("content_filter") => Some(ClientError::Declined),
        _ => None,
    }
}

impl ModelTransport for OpenAiTransport {
    fn send(
        &self,
        binding: &BindingConfig,
        request: &ModelRequest,
        call: Option<CallId>,
    ) -> Result<ModelResponse, TransportError> {
        Self::check_binding(binding).map_err(|message| TransportError::Permanent { message })?;
        let provider = self.dialect.name();
        let url = format!(
            "{}/chat/completions",
            binding.endpoint.trim_end_matches('/')
        );
        let auth = self.api_key.as_ref().map(|k| format!("Bearer {k}"));
        // The call's own ID, under the header the binding names. It goes
        // beside the request: the body is what the model reads.
        let request_id = binding.request_id(call);
        let headers: Vec<(&str, &str)> = auth
            .iter()
            .map(|a| ("authorization", a.as_str()))
            .chain(request_id.iter().map(|(name, id)| (*name, id.as_str())))
            .collect();
        let reply = self
            .client
            .post_json(&url, &headers, &self.body(binding, request))?;
        if !(200..300).contains(&reply.status) {
            return Err(status_error(provider, &reply, declined_or_too_long));
        }
        let body = parse_body(provider, &reply)?;
        let choice = &body["choices"][0];
        if !choice["message"]["refusal"].is_null() || choice["finish_reason"] == "content_filter" {
            return Err(TransportError::Refused {
                message: format!(
                    "{provider} declined the request: {}",
                    choice["message"]["refusal"]
                ),
            });
        }
        if choice["finish_reason"] == "length" {
            return Err(TransportError::DidNotFit {
                message: "the reply was cut off (length); raise the binding's max_output_tokens"
                    .into(),
            });
        }
        let text = choice["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let usage = &body["usage"];
        Ok(ModelResponse {
            text,
            usage: Usage {
                input_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
                output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
                // The provider caches a long prompt's start by itself, and
                // says how much of it a call read from the cache.
                cache_read_tokens: usage["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
                cache_write_tokens: 0,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_memory_model_http::testing::serve_once;

    fn binding(provider: &str, endpoint: &str) -> BindingConfig {
        serde_json::from_value(json!({
            "id": "local",
            "provider": provider,
            "endpoint": endpoint,
            "model": "qwen3:8b",
            "temperature": 0.0,
            "seed": 7,
            "max_output_tokens": 1024
        }))
        .unwrap()
    }

    fn request() -> ModelRequest {
        ModelRequest {
            system: "classify".into(),
            user: "{\"chunks\": []}".into(),
            stable_cuts: Vec::new(),
            response_schema: json!({"type": "object"}),
            enforce_schema: true,
            max_output_tokens: 1024,
        }
    }

    const OK: &str = r#"{"choices": [{"message": {"role": "assistant", "content": "{\"items\": []}", "refusal": null}, "finish_reason": "stop"}],
                         "usage": {"prompt_tokens": 50, "completion_tokens": 9,
                                   "prompt_tokens_details": {"cached_tokens": 32}}}"#;

    #[test]
    fn compatible_servers_get_max_tokens_and_no_auth_header() {
        let (url, server) = serve_once(200, &[], OK);
        let transport = OpenAiTransport::new(Dialect::Compatible, None, Duration::from_secs(5));
        let response = transport
            .send(
                &binding("openai-compatible", &format!("{url}/v1")),
                &request(),
                None,
            )
            .unwrap();
        assert_eq!(response.text, "{\"items\": []}");
        assert_eq!(
            (response.usage.input_tokens, response.usage.output_tokens),
            (50, 9)
        );
        // What the server read from its own cache of the prompt's start.
        assert_eq!(
            (
                response.usage.cache_read_tokens,
                response.usage.cache_write_tokens
            ),
            (32, 0)
        );
        let received = server.join().unwrap();
        assert_eq!(received.request_line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(received.header("authorization"), None);
        let sent: Value = serde_json::from_str(&received.body).unwrap();
        assert_eq!(sent["max_tokens"], 1024);
        assert_eq!(sent["temperature"], 0.0);
        assert_eq!(sent["seed"], 7);
        assert_eq!(sent["messages"][0]["role"], "system");
        assert_eq!(sent["response_format"]["type"], "json_schema");
    }

    #[test]
    fn openai_gets_max_completion_tokens_and_a_bearer_token() {
        let (url, server) = serve_once(200, &[], OK);
        let transport =
            OpenAiTransport::new(Dialect::OpenAi, Some("sk-x".into()), Duration::from_secs(5));
        transport
            .send(&binding("openai", &url), &request(), None)
            .unwrap();
        let received = server.join().unwrap();
        assert_eq!(received.header("authorization"), Some("Bearer sk-x"));
        let sent: Value = serde_json::from_str(&received.body).unwrap();
        assert_eq!(sent["max_completion_tokens"], 1024);
        assert!(sent.get("max_tokens").is_none());
    }

    #[test]
    fn refusals_rate_limits_and_truncation() {
        let transport =
            OpenAiTransport::new(Dialect::OpenAi, Some("k".into()), Duration::from_secs(5));
        let (url, _s) = serve_once(
            200,
            &[],
            r#"{"choices": [{"message": {"content": null, "refusal": "no"}, "finish_reason": "stop"}]}"#,
        );
        assert!(matches!(
            transport.send(&binding("openai", &url), &request(), None),
            Err(TransportError::Refused { .. })
        ));
        let (url, _s) = serve_once(429, &[("retry-after", "3")], "{}");
        assert!(matches!(
            transport.send(&binding("openai", &url), &request(), None),
            Err(TransportError::Transient {
                retry_after_ms: Some(3000),
                ..
            })
        ));
        let (url, _s) = serve_once(
            200,
            &[],
            r#"{"choices": [{"message": {"content": "{", "refusal": null}, "finish_reason": "length"}]}"#,
        );
        assert!(matches!(
            transport.send(&binding("openai", &url), &request(), None),
            Err(TransportError::DidNotFit { .. })
        ));
    }

    #[test]
    fn the_reply_shape_is_sent_only_when_the_request_asks() {
        let transport = OpenAiTransport::new(Dialect::OpenAi, None, Duration::from_secs(5));
        let api = binding("openai", "https://api.openai.com/v1");
        assert_eq!(
            transport.body(&api, &request())["response_format"]["type"],
            "json_schema"
        );
        let free = ModelRequest {
            enforce_schema: false,
            ..request()
        };
        assert!(transport.body(&api, &free).get("response_format").is_none());
    }

    #[test]
    fn oversized_prompts_did_not_fit_and_filtered_ones_are_refused() {
        let transport =
            OpenAiTransport::new(Dialect::OpenAi, Some("k".into()), Duration::from_secs(5));
        let send = |status: u16, body: &str, provider: &str| {
            let (url, _s) = serve_once(status, &[], body);
            transport.send(&binding(provider, &url), &request(), None)
        };

        let too_long = r#"{"error": {"message": "This model's maximum context length is 128000 tokens. However, your messages resulted in 131072 tokens. Please reduce the length of the messages.",
            "type": "invalid_request_error", "param": "messages", "code": "context_length_exceeded"}}"#;
        let err = send(400, too_long, "openai").unwrap_err();
        assert!(
            matches!(&err, TransportError::DidNotFit { message } if message.contains("context_length_exceeded")),
            "{err:?}"
        );

        // Azure OpenAI, configured as an OpenAI-compatible server.
        let filtered = r#"{"error": {"message": "The response was filtered due to the prompt triggering Azure OpenAI's content management policy.",
            "type": null, "param": "prompt", "code": "content_filter", "status": 400,
            "innererror": {"code": "ResponsibleAIPolicyViolation"}}}"#;
        assert!(matches!(
            send(400, filtered, "openai-compatible"),
            Err(TransportError::Refused { .. })
        ));

        // Other bad requests, and the same codes on other statuses, are not
        // something a smaller batch fixes.
        let bad_schema = r#"{"error": {"message": "Invalid schema for response_format 'core_memory_classification'.",
            "type": "invalid_request_error", "param": "response_format", "code": "invalid_value"}}"#;
        assert!(matches!(
            send(400, bad_schema, "openai"),
            Err(TransportError::Permanent { .. })
        ));
        assert!(matches!(
            send(403, filtered, "openai-compatible"),
            Err(TransportError::Permanent { .. })
        ));
    }

    #[test]
    fn a_call_carries_its_id_under_the_header_its_binding_names_and_nowhere_else() {
        let call: CallId = "0f5b7a52-9a55-4d0c-8a0c-2f6f6f1f3c11".parse().unwrap();
        let transport =
            OpenAiTransport::new(Dialect::OpenAi, Some("sk-x".into()), Duration::from_secs(5));
        let sent = |named: bool, call: Option<CallId>| {
            let (url, server) = serve_once(200, &[], OK);
            let mut binding = binding("openai", &url);
            if named {
                binding.request_id_header = Some("x-client-request-id".into());
            }
            transport.send(&binding, &request(), call).unwrap();
            server.join().unwrap()
        };
        // The ID goes beside the request, with the key and not in its
        // place, and never in what the model reads.
        let received = sent(true, Some(call));
        assert_eq!(
            received.header("x-client-request-id"),
            Some(call.to_string().as_str())
        );
        assert_eq!(received.header("authorization"), Some("Bearer sk-x"));
        assert!(!received.body.contains(&call.to_string()));
        // A binding that names no header sends no ID, and neither does a
        // request that has no receipt.
        for received in [sent(false, Some(call)), sent(true, None)] {
            assert_eq!(received.header("x-client-request-id"), None);
            assert!(!received.body.contains(&call.to_string()));
        }
    }
}
