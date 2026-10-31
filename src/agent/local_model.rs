//! Shared loopback Ollama transport and fail-closed structured output protocol.
#![allow(dead_code)] // Not wired to product inference.

use std::net::SocketAddr;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::workflow::{LocalModel, ModelError, ModelFuture, ModelRequest, ModelResponse};

pub(crate) struct ModelConfig {
    pub address: SocketAddr,
    pub model: String,
    pub timeout: Duration,
    pub max_response_bytes: usize,
}

impl ModelConfig {
    pub(crate) fn validate(&self) -> Result<(), ModelError> {
        if !self.address.ip().is_loopback()
            || self.address.port() == 0
            || self.model.is_empty()
            || self.model.len() > 128
            || self.model.to_ascii_lowercase().contains("cloud")
            || !self
                .model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
            || self.timeout < Duration::from_millis(100)
            || self.timeout > Duration::from_secs(120)
            || self.max_response_bytes == 0
            || self.max_response_bytes > 1024 * 1024
        {
            return Err(ModelError::InvalidConfiguration(
                "model transport requires a local model, loopback port and bounded timeout/response".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) struct LocalModelAdapter {
    config: ModelConfig,
    client: Client,
}

impl LocalModelAdapter {
    pub(crate) fn new(config: ModelConfig) -> Result<Self, ModelError> {
        config.validate()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                ModelError::Unavailable(format!("local HTTP client failed: {error}"))
            })?;
        Ok(Self { config, client })
    }

    pub(crate) async fn complete_turn(
        &mut self,
        prompt: String,
        input: Value,
        definitions: &[Value],
    ) -> Result<ModelTurn, ModelError> {
        let response = self
            .complete(ModelRequest {
                prompt,
                input,
                output_schema: turn_schema(definitions)?,
            })
            .await?;
        parse_turn(response.output)
    }

    async fn request(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
        validate_schema(&request.output_schema, 0)?;
        let schema = request.output_schema.clone();
        let content = self
            .chat_content(json!({
                "model": self.config.model,
                "messages": [
                    {"role": "system", "content": request.prompt},
                    {"role": "user", "content": request.input.to_string()}
                ],
                "stream": false, "think": false, "format": request.output_schema
            }))
            .await?;
        let output = serde_json::from_str(&content).map_err(|_| ModelError::InvalidResponse)?;
        validate_output(&schema, &output, 0)?;
        Ok(ModelResponse { output })
    }

    /// Existing intent/routing keeps its prompts and response validators.
    pub(crate) async fn chat_content(&self, payload: Value) -> Result<String, ModelError> {
        let response = self.chat_response(payload).await?;
        response["message"]["content"]
            .as_str()
            .map(str::to_owned)
            .ok_or(ModelError::InvalidResponse)
    }

    pub(crate) async fn chat_response(&self, payload: Value) -> Result<Value, ModelError> {
        if payload["model"] != self.config.model
            || payload["stream"] != false
            || payload["think"] != false
        {
            return Err(ModelError::InvalidConfiguration(
                "invalid local chat payload".into(),
            ));
        }
        if serde_json::to_vec(&payload)
            .map_err(|_| {
                ModelError::InvalidConfiguration("chat payload cannot be serialized".into())
            })?
            .len()
            > 128 * 1024
        {
            return Err(ModelError::InvalidConfiguration(
                "local chat request exceeds 128 KiB".into(),
            ));
        }
        let mut response = self
            .client
            .post(format!("http://{}/api/chat", self.config.address))
            .timeout(self.config.timeout)
            .json(&payload)
            .send()
            .await
            .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(ModelError::HttpStatus(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > self.config.max_response_bytes.saturating_sub(body.len()) {
                return Err(ModelError::ResponseTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        let response: Value =
            serde_json::from_slice(&body).map_err(|_| ModelError::InvalidResponse)?;
        if response["done"] != true || !response["message"].is_object() {
            return Err(ModelError::InvalidResponse);
        }
        Ok(response)
    }
}

/// The supported schema subset is explicit: unknown keywords fail before I/O.
pub(crate) fn validate_schema(schema: &Value, depth: usize) -> Result<(), ModelError> {
    let invalid =
        || ModelError::InvalidConfiguration("unsupported or invalid output schema".into());
    if depth > 32 {
        return Err(invalid());
    }
    let object = schema.as_object().ok_or_else(invalid)?;
    for key in object.keys() {
        if ![
            "type",
            "properties",
            "required",
            "additionalProperties",
            "items",
            "enum",
            "const",
            "oneOf",
            "minItems",
            "maxItems",
            "minLength",
            "maxLength",
            "description",
        ]
        .contains(&key.as_str())
        {
            return Err(invalid());
        }
    }
    if object
        .get("description")
        .is_some_and(|value| !value.is_string())
    {
        return Err(invalid());
    }
    if object.get("type").is_some_and(|kind| {
        !matches!(
            kind.as_str(),
            Some("object" | "array" | "string" | "integer" | "number" | "boolean" | "null")
        )
    }) {
        return Err(invalid());
    }
    if let Some(choices) = object.get("oneOf") {
        let choices = choices
            .as_array()
            .filter(|choices| !choices.is_empty())
            .ok_or_else(invalid)?;
        for choice in choices {
            validate_schema(choice, depth + 1)?;
        }
    } else if !matches!(
        object.get("type").and_then(Value::as_str),
        Some("object" | "array" | "string" | "integer" | "number" | "boolean" | "null")
    ) {
        return Err(invalid());
    }
    if let Some(properties) = object.get("properties") {
        for property in properties.as_object().ok_or_else(invalid)?.values() {
            validate_schema(property, depth + 1)?;
        }
    }
    if let Some(required) = object.get("required") {
        let required = required.as_array().ok_or_else(invalid)?;
        for name in required {
            let name = name.as_str().ok_or_else(invalid)?;
            if object.get("properties").and_then(|p| p.get(name)).is_none() {
                return Err(invalid());
            }
        }
    }
    if object
        .get("additionalProperties")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err(invalid());
    }
    if ["properties", "required", "additionalProperties"]
        .iter()
        .any(|key| object.contains_key(*key))
        && object.get("type").and_then(Value::as_str) != Some("object")
        || object.contains_key("items")
            && object.get("type").and_then(Value::as_str) != Some("array")
    {
        return Err(invalid());
    }
    if let Some(items) = object.get("items") {
        validate_schema(items, depth + 1)?;
    }
    if object.get("type").and_then(Value::as_str) == Some("array") && object.get("items").is_none()
    {
        return Err(invalid());
    }
    if let Some(values) = object.get("enum") {
        if values.as_array().is_none_or(Vec::is_empty) {
            return Err(invalid());
        }
    }
    for key in ["minItems", "maxItems", "minLength", "maxLength"] {
        if object
            .get(key)
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err(invalid());
        }
    }
    for (min, max, kind) in [
        ("minItems", "maxItems", "array"),
        ("minLength", "maxLength", "string"),
    ] {
        if (object.contains_key(min) || object.contains_key(max))
            && object.get("type").and_then(Value::as_str) != Some(kind)
            || object
                .get(min)
                .and_then(Value::as_u64)
                .zip(object.get(max).and_then(Value::as_u64))
                .is_some_and(|(min, max)| min > max)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(crate) fn validate_output(
    schema: &Value,
    value: &Value,
    depth: usize,
) -> Result<(), ModelError> {
    if depth > 32 {
        return Err(ModelError::InvalidResponse);
    }
    if let Some(choices) = schema.get("oneOf").and_then(Value::as_array) {
        if choices
            .iter()
            .filter(|choice| validate_output(choice, value, depth + 1).is_ok())
            .count()
            != 1
        {
            return Err(ModelError::InvalidResponse);
        }
    }
    let valid_type = match schema.get("type").and_then(Value::as_str) {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("string") => value.is_string(),
        Some("integer") => value.as_i64().is_some() || value.as_u64().is_some(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        None if schema.get("oneOf").is_some() => true,
        _ => false,
    };
    if !valid_type
        || schema
            .get("const")
            .is_some_and(|constant| constant != value)
        || schema
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| !values.contains(value))
    {
        return Err(ModelError::InvalidResponse);
    }
    if let Some(object) = value.as_object() {
        if schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| {
                required
                    .iter()
                    .any(|name| name.as_str().is_none_or(|name| !object.contains_key(name)))
            })
        {
            return Err(ModelError::InvalidResponse);
        }
        for (name, value) in object {
            if let Some(property) = schema.get("properties").and_then(|p| p.get(name)) {
                validate_output(property, value, depth + 1)?;
            } else if schema["additionalProperties"] == false {
                return Err(ModelError::InvalidResponse);
            }
        }
    }
    if let Some(values) = value.as_array() {
        check_length(schema, values.len(), "minItems", "maxItems")?;
        if let Some(items) = schema.get("items") {
            for value in values {
                validate_output(items, value, depth + 1)?;
            }
        }
    }
    if let Some(text) = value.as_str() {
        check_length(schema, text.chars().count(), "minLength", "maxLength")?;
    }
    Ok(())
}

fn check_length(schema: &Value, length: usize, min: &str, max: &str) -> Result<(), ModelError> {
    if schema
        .get(min)
        .and_then(Value::as_u64)
        .is_some_and(|min| (length as u64) < min)
        || schema
            .get(max)
            .and_then(Value::as_u64)
            .is_some_and(|max| length as u64 > max)
    {
        return Err(ModelError::InvalidResponse);
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ModelTurn {
    Final { content: String },
    ToolCalls { calls: Vec<ToolCall> },
}

pub(crate) fn turn_schema(definitions: &[Value]) -> Result<Value, ModelError> {
    let mut calls = Vec::new();
    let mut names = std::collections::HashSet::new();
    for definition in definitions {
        let name = definition["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                ModelError::InvalidConfiguration("tool definition has no name".into())
            })?;
        if !names.insert(name)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return Err(ModelError::InvalidConfiguration(
                "invalid or duplicate tool name".into(),
            ));
        }
        validate_schema(&definition["parameters"], 0)?;
        if definition["parameters"]["type"] != "object" {
            return Err(ModelError::InvalidConfiguration(
                "tool parameters must be an object schema".into(),
            ));
        }
        calls.push(json!({
            "type":"object", "properties": {
                "id":{"type":"string","minLength":1,"maxLength":128},
                "name":{"type":"string","const":name},
                "arguments":definition["parameters"]
            }, "required":["id","name","arguments"], "additionalProperties":false
        }));
    }
    let final_reply = json!({
        "type":"object", "properties":{"kind":{"type":"string","const":"final"},"content":{"type":"string"}},
        "required":["kind","content"],"additionalProperties":false
    });
    if calls.is_empty() {
        return Ok(final_reply);
    }
    Ok(json!({"oneOf":[final_reply, {
        "type":"object","properties":{
            "kind":{"type":"string","const":"tool_calls"},
            "calls":{"type":"array","minItems":1,"maxItems":8,"items":{"oneOf":calls}}
        },"required":["kind","calls"],"additionalProperties":false
    }]}))
}

pub(crate) fn parse_turn(output: Value) -> Result<ModelTurn, ModelError> {
    let turn: ModelTurn =
        serde_json::from_value(output).map_err(|_| ModelError::InvalidResponse)?;
    if let ModelTurn::ToolCalls { calls } = &turn {
        let mut ids = std::collections::HashSet::new();
        if calls.is_empty()
            || calls.len() > 8
            || calls.iter().any(|call| {
                call.id.trim().is_empty()
                    || call.id.len() > 128
                    || !ids.insert(&call.id)
                    || call.name.is_empty()
                    || !call.arguments.is_object()
            })
        {
            return Err(ModelError::InvalidResponse);
        }
    }
    Ok(turn)
}

fn transport_error(error: reqwest::Error) -> ModelError {
    if error.is_timeout() {
        ModelError::TimedOut
    } else {
        ModelError::Unavailable(format!("local HTTP request failed: {error}"))
    }
}

impl LocalModel for LocalModelAdapter {
    fn complete<'a>(&'a mut self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(self.request(request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
    use tokio::net::TcpListener;

    struct Mock {
        model: LocalModelAdapter,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn config(address: SocketAddr) -> ModelConfig {
        ModelConfig {
            address,
            model: "mock-model".into(),
            timeout: Duration::from_millis(100),
            max_response_bytes: 8192,
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            prompt: "mock".into(),
            input: json!({"request": "test"}),
            output_schema: json!({"type": "object"}),
        }
    }

    async fn mock(status: StatusCode, body: String, delay: Duration) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/chat",
            post(move |Json(input): Json<serde_json::Value>| {
                let body = body.clone();
                async move {
                    assert_eq!(input["model"], "mock-model");
                    assert_eq!(input["stream"], false);
                    assert_eq!(input["think"], false);
                    assert_eq!(input["messages"][1]["content"], "{\"request\":\"test\"}");
                    tokio::time::sleep(delay).await;
                    (
                        status,
                        [("location", "http://127.0.0.1:9/must-not-follow")],
                        body,
                    )
                        .into_response()
                }
            }),
        );
        Mock {
            model: LocalModelAdapter::new(config(address)).unwrap(),
            task: tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }),
        }
    }

    #[test]
    fn configuration_rejects_non_loopback_and_unbounded_transport() {
        for address in ["192.0.2.1:11434", "127.0.0.1:0"] {
            assert!(LocalModelAdapter::new(config(address.parse().unwrap())).is_err());
        }
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.model = "test-cloud".into();
        assert!(LocalModelAdapter::new(invalid).is_err());
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.timeout = Duration::ZERO;
        assert!(LocalModelAdapter::new(invalid).is_err());
        let mut invalid = config("127.0.0.1:11434".parse().unwrap());
        invalid.max_response_bytes = 0;
        assert!(LocalModelAdapter::new(invalid).is_err());
    }

    #[tokio::test]
    async fn mock_success_and_invalid_json_are_distinct() {
        for (content, done, valid) in [
            (r#"{"ok":true}"#, true, true),
            ("not JSON", true, false),
            ("{}", false, false),
        ] {
            let body = json!({"message": {"content": content}, "done": done}).to_string();
            let mut server = mock(StatusCode::OK, body, Duration::ZERO).await;
            let result = server.model.complete(request()).await;
            if valid {
                assert_eq!(result.unwrap().output, json!({"ok":true}));
            } else {
                assert_eq!(result, Err(ModelError::InvalidResponse));
            }
        }
    }

    #[tokio::test]
    async fn redirect_http_error_size_and_deadline_fail_closed() {
        for status in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let mut server = mock(status, String::new(), Duration::ZERO).await;
            assert_eq!(
                server.model.complete(request()).await,
                Err(ModelError::HttpStatus(status.as_u16()))
            );
        }
        let mut server = mock(StatusCode::OK, "x".repeat(8193), Duration::ZERO).await;
        assert_eq!(
            server.model.complete(request()).await,
            Err(ModelError::ResponseTooLarge)
        );
        let mut server = mock(StatusCode::OK, String::new(), Duration::from_secs(1)).await;
        let started = std::time::Instant::now();
        assert_eq!(
            server.model.complete(request()).await,
            Err(ModelError::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_millis(800));
    }

    #[tokio::test]
    async fn absent_service_has_no_remote_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let mut model = LocalModelAdapter::new(config(address)).unwrap();
        assert!(matches!(
            model.complete(request()).await,
            Err(ModelError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn structured_output_rejects_wrong_types_missing_and_extra_fields() {
        let schema = json!({"type":"object", "properties":{"ok":{"type":"boolean"}},
            "required":["ok"],"additionalProperties":false});
        for (output, valid) in [
            (json!({"ok":true}), true),
            (json!({"ok":"yes"}), false),
            (json!({}), false),
            (json!({"ok":true,"extra":1}), false),
            (json!([]), false),
        ] {
            let body = json!({"message":{"content":output.to_string()},"done":true}).to_string();
            let mut server = mock(StatusCode::OK, body, Duration::ZERO).await;
            let mut request = request();
            request.output_schema = schema.clone();
            let result = server.model.complete(request).await;
            assert_eq!(result.is_ok(), valid, "{output}");
            if !valid {
                assert_eq!(result, Err(ModelError::InvalidResponse));
            }
        }
    }

    #[tokio::test]
    async fn invalid_schema_and_oversized_request_are_rejected_before_network() {
        let mut model = LocalModelAdapter::new(config("127.0.0.1:9".parse().unwrap())).unwrap();
        for schema in [
            json!({"type":"object","pattern":".*"}),
            json!({"type":"unknown","oneOf":[{"type":"string"}]}),
            json!({"type":"array"}),
            json!({"type":"string","minLength":2,"maxLength":1}),
            json!({"type":"object","required":["missing"]}),
            json!({"oneOf":[]}),
        ] {
            let mut request = request();
            request.output_schema = schema;
            assert!(matches!(
                model.complete(request).await,
                Err(ModelError::InvalidConfiguration(_))
            ));
        }
        let mut request = request();
        request.prompt = "x".repeat(128 * 1024);
        assert!(matches!(
            model.complete(request).await,
            Err(ModelError::InvalidConfiguration(_))
        ));
    }

    #[tokio::test]
    async fn tool_calls_are_schema_bound_and_have_unique_ids() {
        use crate::agent::perm::PermissionPolicy;
        struct Pure;
        impl PermissionPolicy for Pure {
            fn allow(&self, _: &str) -> bool {
                true
            }
        }
        let definitions = crate::agent::tools::workflow::registry().definitions(&Pure);
        let schema = turn_schema(&definitions).unwrap();
        validate_schema(&schema, 0).unwrap();
        for (output, valid) in [
            (json!({"kind":"final","content":"done"}), true),
            (
                json!({"kind":"tool_calls","calls":[{"id":"c1","name":"rumi_workflow_echo","arguments":{"text":"actual"}}]}),
                true,
            ),
            (
                json!({"kind":"tool_calls","calls":[{"id":"c1","name":"shell","arguments":{}}]}),
                false,
            ),
            (json!({"kind":"tool_calls","calls":[]}), false),
            (
                json!({"kind":"tool_calls","calls":[{"id":"c1","name":"rumi_workflow_echo","arguments":{"text":1}}]}),
                false,
            ),
            (
                json!({"kind":"tool_calls","calls":[{"id":"c1","name":"rumi_workflow_echo","arguments":{"text":"x"}},
                {"id":"c1","name":"rumi_workflow_echo","arguments":{"text":"x"}}]}),
                false,
            ),
        ] {
            let mut server = mock(
                StatusCode::OK,
                json!({"message":{"content":output.to_string()},"done":true}).to_string(),
                Duration::ZERO,
            )
            .await;
            let result = server
                .model
                .complete_turn("mock".into(), json!({"request":"test"}), &definitions)
                .await;
            assert_eq!(result.is_ok(), valid, "{output}");
        }
        assert!(turn_schema(&[definitions[0].clone(), definitions[0].clone()]).is_err());
        assert!(validate_output(
            &turn_schema(&[]).unwrap(),
            &json!({"kind":"tool_calls","calls":[]}),
            0
        )
        .is_err());
        assert!(parse_turn(
            json!({"kind":"tool_calls","calls":[{"id":"","name":"x","arguments":{}}]})
        )
        .is_err());
    }
}
