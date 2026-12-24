//! Rig-native one-shot model calls.
//!
//! This is the boundary for plain completion requests outside a tool-calling agent
//! run. Rumi supplies configuration and a Rig [`Message`]; Rig owns provider wire
//! encoding, HTTP transport, response decoding and error classification.

use rig_core::completion::CompletionRequest;
use rig_core::message::{AssistantContent, Message};
use rig_core::providers::openai::OpenAIConfig;
use serde_json::Value;

/// Everything needed to address one OpenAI-compatible chat model.
#[derive(Clone, Debug)]
pub struct ModelEndpoint {
    /// Provider base URL (already normalized from Rumi's chat-completions URL).
    pub base_url: String,
    /// API key; kept out of Debug output by the wrapper below.
    pub api_key: String,
    /// Model name passed to the provider.
    pub model: String,
}

impl ModelEndpoint {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
        }
    }
}

/// Build a Rig agent model for an endpoint. All provider construction lives in
/// this runtime crate; callers clone this handle for agents and retries.
pub fn agent_model(
    endpoint: &ModelEndpoint,
) -> impl Into<rig_core::DynModel<rig_core::operation::Completion>> + Clone + 'static {
    OpenAIConfig::new(endpoint.api_key.clone())
        .with_base_url(endpoint.base_url.clone())
        .client()
        .chat(endpoint.model.clone())
}

/// Per-request generation settings translated to Rig's typed request builder.
#[derive(Clone, Debug, Default)]
pub struct RequestSettings {
    /// Sampling temperature. `None` leaves the provider default.
    pub temperature: Option<f64>,
    /// Output token cap. `None` leaves the provider default.
    pub max_tokens: Option<u64>,
    /// Provider-specific fields merged into the request by Rig.
    pub additional_params: Value,
}

impl RequestSettings {
    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_additional_params(mut self, params: Value) -> Self {
        self.additional_params = params;
        self
    }
}

/// Why a one-shot completion could not produce usable assistant text.
#[derive(Debug)]
pub enum ModelCallError {
    /// The provider call failed (transport, HTTP status, malformed reply, ...).
    Provider(rig_core::ProviderError),
    /// The provider returned a response marked aborted/error instead of text.
    NotCompleted,
    /// The model requested a tool, which a plain one-shot call cannot execute.
    ToolCallInsteadOfText,
    /// The model returned no non-empty text.
    EmptyText,
}

impl ModelCallError {
    /// HTTP status reported by the provider, when one is available.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Provider(error) => error.report().http_status,
            _ => None,
        }
    }

    /// Rig's error kind code, useful for logs without exposing response bodies.
    pub fn kind_code(&self) -> &'static str {
        match self {
            Self::Provider(error) => error.report().kind.code(),
            Self::NotCompleted => "aborted",
            Self::ToolCallInsteadOfText => "tool_call",
            Self::EmptyText => "empty_response",
        }
    }

    /// Whether retrying the same request may help, according to Rig's error report.
    pub fn retryable(&self) -> bool {
        match self {
            Self::Provider(error) => error.report().retryable,
            _ => false,
        }
    }
}

impl std::fmt::Display for ModelCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provider(error) => {
                write!(f, "模型请求失败（Rig：{}）", error.report().kind.code())
            }
            Self::NotCompleted => f.write_str("模型未完成回复"),
            Self::ToolCallInsteadOfText => f.write_str("模型返回了工具调用，而不是正文"),
            Self::EmptyText => f.write_str("模型未返回正文"),
        }
    }
}

impl std::error::Error for ModelCallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Provider(error) => Some(error),
            _ => None,
        }
    }
}

/// Plain text extracted from a successful one-shot completion.
#[derive(Debug, Clone)]
pub struct TextReply {
    pub text: String,
}

/// Call one model once and return its assistant text.
///
/// No tools are advertised and no loop is started. Rumi's model-routing decision
/// (which endpoint/model receives the call) stays with the caller.
pub async fn complete_text(
    endpoint: &ModelEndpoint,
    system: &str,
    message: Message,
    settings: &RequestSettings,
) -> Result<TextReply, ModelCallError> {
    let client = OpenAIConfig::new(endpoint.api_key.clone())
        .with_base_url(endpoint.base_url.clone())
        .client();
    let model = client.chat(endpoint.model.clone());
    let mut request = CompletionRequest::new(message).preamble(system.to_string());
    if let Some(temperature) = settings.temperature {
        request = request.temperature(temperature);
    }
    if let Some(max_tokens) = settings.max_tokens {
        request = request.max_tokens(max_tokens);
    }
    if !settings.additional_params.is_null() {
        request = request.additional_params(settings.additional_params.clone());
    }
    let response = model
        .call(request)
        .await
        .map_err(ModelCallError::Provider)?;
    if response.error.is_some() || response.aborted.is_some() {
        return Err(ModelCallError::NotCompleted);
    }
    let text = assistant_text(response.choice)?;
    Ok(TextReply { text })
}

/// Flatten assistant content into the single text reply Rumi's one-shot callers use.
/// Any tool call makes the reply unusable for a plain-text caller; non-text blocks
/// (for example provider reasoning metadata) are ignored.
pub fn assistant_text(choice: Vec<AssistantContent>) -> Result<String, ModelCallError> {
    let mut text = String::new();
    for block in choice {
        match block {
            AssistantContent::ToolCall(_) => return Err(ModelCallError::ToolCallInsteadOfText),
            AssistantContent::Text(block) if text.is_empty() => text = block.text,
            AssistantContent::Text(block) => text.push_str(&block.text),
            _ => {}
        }
    }
    if text.trim().is_empty() {
        return Err(ModelCallError::EmptyText);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::Text;

    fn text(value: &str) -> AssistantContent {
        AssistantContent::Text(Text::new(value))
    }

    #[test]
    fn assistant_text_concatenates_text_blocks_and_rejects_empty_or_tool_calls() {
        let joined = assistant_text(vec![text("第一段"), text("，第二段")]).unwrap();
        assert_eq!(joined, "第一段，第二段");
        assert!(matches!(
            assistant_text(vec![text("   ")]),
            Err(ModelCallError::EmptyText)
        ));
        assert!(matches!(
            assistant_text(vec![]),
            Err(ModelCallError::EmptyText)
        ));
    }

    #[test]
    fn request_settings_chain() {
        let settings = RequestSettings::default()
            .with_temperature(0.0)
            .with_max_tokens(4096)
            .with_additional_params(
                serde_json::json!({"chat_template_kwargs":{"enable_thinking":false}}),
            );
        assert_eq!(settings.temperature, Some(0.0));
        assert_eq!(settings.max_tokens, Some(4096));
        assert_eq!(
            settings.additional_params["chat_template_kwargs"]["enable_thinking"],
            false
        );
    }
}

/// Ask Rig for one typed value using a native typed prompt.
///
/// The target type's JSON Schema becomes the run's structured-output schema;
/// Rig owns schema generation, provider enforcement where supported, tolerant
/// JSON parsing, and retry-on-empty/invalid attempts. No tool is advertised,
/// so this cannot execute anything on the host. Intended for short routing and
/// classification calls, not tool-using agent turns.
pub async fn complete_typed<T>(
    endpoint: &ModelEndpoint,
    instructions: &str,
    input: Message,
    settings: &RequestSettings,
    retries: usize,
) -> Result<T, rig_agent::completion::StructuredOutputError>
where
    T: schemars::JsonSchema
        + serde::de::DeserializeOwned
        + rig_core::wasm_compat::WasmCompatSend
        + 'static,
{
    use rig_agent::agent::AgentBuilder;

    let mut builder = AgentBuilder::new(agent_model(endpoint))
        .preamble(instructions.to_string())
        .temperature(0.0);
    if let Some(max_tokens) = settings.max_tokens {
        builder = builder.max_tokens(max_tokens);
    }
    if !settings.additional_params.is_null() {
        builder = builder.additional_params(settings.additional_params.clone());
    }
    let response = builder
        .build()
        .prompt_typed::<T>(input)
        .retries(retries)
        .await?;
    Ok(response.output)
}

#[cfg(test)]
mod typed_tests {
    use super::*;
    use serde_json::Value;

    #[derive(Debug, PartialEq, serde::Deserialize, schemars::JsonSchema)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Decision {
        Reply { text: String },
        Task { goal: Option<String> },
    }

    #[tokio::test]
    async fn typed_prompt_sends_schema_and_rig_retries_invalid_json() {
        use std::sync::{Arc, Mutex};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorder = Arc::clone(&seen);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let recorder = Arc::clone(&recorder);
                let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async move {
                    recorder.lock().unwrap().push(body);
                    let content = if attempt == 0 {
                        "这不是结构化决定，也没有提交参数。"
                    } else {
                        r#"{"kind":"reply","text":"当前没有发送入口。"}"#
                    };
                    axum::Json(serde_json::json!({
                        "id": "fixture", "object": "chat.completion", "created": 1, "model": "mock",
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": content}}]
                    }))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let endpoint = ModelEndpoint::new(url, "fixture-key", "mock-model");
        let settings = RequestSettings::default()
            .with_temperature(0.0)
            .with_max_tokens(4096)
            .with_additional_params(
                serde_json::json!({"chat_template_kwargs":{"enable_thinking":false}}),
            );
        let decision: Decision = complete_typed(
            &endpoint,
            "只返回一个 JSON 对象。",
            Message::user("当前没有发送入口。"),
            &settings,
            1,
        )
        .await
        .unwrap();
        server.abort();
        assert_eq!(
            decision,
            Decision::Reply {
                text: "当前没有发送入口。".into()
            }
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert!(
                request.get("tools").is_none(),
                "typed prompt must not advertise host tools"
            );
            let format = &request["response_format"];
            assert_eq!(format["type"], "json_schema", "{request}");
            assert!(format["json_schema"]["schema"].is_object(), "{request}");
        }
        assert_eq!(requests[0]["model"], "mock-model");
    }
}
