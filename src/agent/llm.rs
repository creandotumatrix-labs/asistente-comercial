//! Anthropic-compatible Messages API client with tool-use support. Messages are kept
//! as raw JSON values so they round-trip cleanly through Postgres (replay/audit)
//! without a lossy intermediate type.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::config::{LlmConfig, LlmProvider};

const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const OPENROUTER_ENDPOINT: &str = "https://openrouter.ai/api/v1/messages";

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
}

#[derive(Debug, Clone)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    // Not inspected by the caller yet (the tool-use loop only checks
    // `tool_uses`/`text`); kept for future stop-reason-specific handling
    // (e.g. `max_tokens`).
    #[allow(dead_code)]
    pub stop_reason: String,
    /// `{ "role": "assistant", "content": [...] }` — append verbatim to history.
    pub assistant_message: Value,
    /// Concatenated text blocks (the user-facing reply when there are no tools).
    pub text: String,
    pub tool_uses: Vec<ToolUse>,
}

impl LlmClient {
    pub fn new(http: reqwest::Client, config: LlmConfig) -> Self {
        Self { http, config }
    }

    fn request(
        &self,
        system: &str,
        messages: &[Value],
        tools: &[Value],
    ) -> reqwest::RequestBuilder {
        let body = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "system": system,
            "messages": messages,
            "tools": tools,
        });

        let api_key = &self.config.api_key;
        match &self.config.provider {
            LlmProvider::Anthropic { version } => self
                .http
                .post(ANTHROPIC_ENDPOINT)
                .header("x-api-key", api_key.as_str())
                .header("anthropic-version", version.as_str()),
            LlmProvider::OpenRouter => self.http.post(OPENROUTER_ENDPOINT).bearer_auth(api_key),
        }
        .json(&body)
    }

    pub async fn create(
        &self,
        system: &str,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<LlmResponse> {
        let resp = self.request(system, messages, tools).send().await?;

        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let provider = match self.config.provider {
                LlmProvider::Anthropic { .. } => "anthropic",
                LlmProvider::OpenRouter => "openrouter",
            };
            return Err(anyhow!("{provider} error ({status}): {v}"));
        }

        let content = v
            .get("content")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();

        let mut text = String::new();
        let mut tool_uses = Vec::new();
        for block in &content {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(|x| x.as_str()) {
                        text.push_str(t);
                    }
                }
                Some("tool_use") => tool_uses.push(ToolUse {
                    id: block
                        .get("id")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name: block
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    input: block.get("input").cloned().unwrap_or_else(|| json!({})),
                }),
                _ => {}
            }
        }

        let stop_reason = v
            .get("stop_reason")
            .and_then(|x| x.as_str())
            .unwrap_or("end_turn")
            .to_string();

        Ok(LlmResponse {
            stop_reason,
            assistant_message: json!({ "role": "assistant", "content": content }),
            text,
            tool_uses,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_request_uses_bearer_auth_and_preserves_tool_history() {
        let client = LlmClient::new(
            reqwest::Client::new(),
            LlmConfig {
                provider: LlmProvider::OpenRouter,
                api_key: "test-key".into(),
                model: "google/gemini-3.1-flash-lite".into(),
                max_tokens: 1024,
            },
        );
        let messages = [
            json!({"role": "user", "content": "¿Cuál es el horario?"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "faq", "input": {}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "9 a 17"}
            ]}),
        ];
        let tools = [json!({
            "name": "faq",
            "description": "Read the FAQ",
            "input_schema": {"type": "object"}
        })];

        let request = client
            .request("Answer in Spanish", &messages, &tools)
            .build()
            .unwrap();

        assert_eq!(
            request.url().as_str(),
            "https://openrouter.ai/api/v1/messages"
        );
        assert_eq!(request.headers()["authorization"], "Bearer test-key");
        assert!(!request.headers().contains_key("x-api-key"));
        assert!(!request.headers().contains_key("anthropic-version"));
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "google/gemini-3.1-flash-lite",
                "max_tokens": 1024,
                "system": "Answer in Spanish",
                "messages": messages,
                "tools": tools,
            })
        );
    }

    #[test]
    fn direct_anthropic_request_keeps_its_authentication_and_version() {
        let client = LlmClient::new(
            reqwest::Client::new(),
            LlmConfig {
                provider: LlmProvider::Anthropic {
                    version: "2023-06-01".into(),
                },
                api_key: "test-key".into(),
                model: "claude-sonnet-4-6".into(),
                max_tokens: 1024,
            },
        );

        let request = client.request("", &[], &[]).build().unwrap();

        assert_eq!(
            request.url().as_str(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(request.headers()["x-api-key"], "test-key");
        assert_eq!(request.headers()["anthropic-version"], "2023-06-01");
        assert!(!request.headers().contains_key("authorization"));
    }
}
