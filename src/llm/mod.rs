use crate::config::{read_secret_file, LlmConfig};
use crate::db::models::DecisionOption;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceItem {
    /// Stable ID: `rule:<id>`, `bloom:<issue_key>`, or `sb:<chunk_id>`.
    pub id: String,
    pub source_kind: String, // "taste_rule" | "bloom_decision" | "second_brain"
    pub is_must: bool,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchRequest {
    pub question: String,
    pub context_summary: Option<String>,
    pub options: Vec<DecisionOption>,
    pub evidence: Vec<EvidenceItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchResponse {
    pub matched: bool,
    #[serde(default)]
    pub choice: Option<String>,
    #[serde(default)]
    pub answer_text: Option<String>,
    #[serde(default)]
    pub citation_ids: Vec<String>,
    #[serde(default)]
    pub verbatim_excerpt: Option<String>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait LlmProvider: Send + Sync {
    fn match_decision<'a>(&'a self, req: &'a MatchRequest) -> BoxFuture<'a, Result<MatchResponse>>;
    /// Extracts candidate preferences strictly from authenticated operator text.
    /// Untrusted agent questions and context are intentionally NOT passed here.
    fn extract_preferences<'a>(
        &'a self,
        operator_reply: &'a str,
        project_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<serde_json::Value>>>;
}

pub struct NullLlmProvider;

impl LlmProvider for NullLlmProvider {
    fn match_decision<'a>(&'a self, _req: &'a MatchRequest) -> BoxFuture<'a, Result<MatchResponse>> {
        Box::pin(async {
            Ok(MatchResponse {
                matched: false,
                choice: None,
                answer_text: None,
                citation_ids: vec![],
                verbatim_excerpt: None,
            })
        })
    }

    fn extract_preferences<'a>(
        &'a self,
        _operator_reply: &'a str,
        _project_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<serde_json::Value>>> {
        Box::pin(async { Ok(vec![]) })
    }
}

pub struct HttpLlmProvider {
    client: reqwest::Client,
    provider: String,
    base_url: String,
    model: String,
    api_key: String,
}

impl HttpLlmProvider {
    pub fn from_config(cfg: &LlmConfig) -> Result<Self> {
        let api_key = if let Some(ref f) = cfg.api_key_file {
            read_secret_file(f)?
        } else if let Some(ref env_name) = cfg.api_key_env {
            std::env::var(env_name)
                .with_context(|| format!("missing LLM API key env var {}", env_name))?
        } else {
            String::new()
        };

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(cfg.timeout_ms.min(5000)))
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .build()?;

        Ok(Self {
            client,
            provider: cfg.provider.clone(),
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            model: cfg.model.clone(),
            api_key,
        })
    }

    async fn complete_json(&self, system_prompt: &str, user_prompt: &str) -> Result<serde_json::Value> {
        let raw_text = if self.provider == "anthropic" {
            let url = format!("{}/v1/messages", self.base_url);
            let mut req = self.client.post(&url).header("anthropic-version", "2023-06-01");
            if !self.api_key.is_empty() {
                req = req.header("x-api-key", &self.api_key);
            }
            let body = serde_json::json!({
                "model": self.model,
                "max_tokens": 512,
                "temperature": 0,
                "system": system_prompt,
                "messages": [{ "role": "user", "content": user_prompt }]
            });
            let resp = req.json(&body).send().await?.error_for_status()?;
            let v: serde_json::Value = resp.json().await?;
            v.get("content")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("text"))
                .and_then(|t| t.as_str())
                .ok_or_else(|| anyhow!("missing anthropic text response"))?
                .to_string()
        } else {
            let url = format!("{}/chat/completions", self.base_url);
            let mut req = self.client.post(&url);
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }
            let body = serde_json::json!({
                "model": self.model,
                "temperature": 0,
                "response_format": { "type": "json_object" },
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt }
                ]
            });
            let resp = req.json(&body).send().await?.error_for_status()?;
            let v: serde_json::Value = resp.json().await?;
            v.get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(|t| t.as_str())
                .ok_or_else(|| anyhow!("missing openai-compat content response"))?
                .to_string()
        };

        parse_json_lenient(&raw_text)
    }
}

pub fn parse_json_lenient(raw: &str) -> Result<serde_json::Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(v);
    }
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim())
        .and_then(|s| s.strip_suffix("```"))
        .map(|s| s.trim())
        .unwrap_or(trimmed);
    serde_json::from_str::<serde_json::Value>(stripped)
        .map_err(|e| anyhow!("invalid JSON from LLM: {}", e))
}

const MATCH_SYSTEM_PROMPT: &str = r#"You are a strict decision matcher. Decide whether the provided evidence UNAMBIGUOUSLY answers the agent's question.
Return ONLY valid JSON:
{"matched": bool, "choice": string|null, "answer_text": string|null, "citation_ids": [string], "verbatim_excerpt": string|null}
Rules:
- Set matched=true ONLY if an evidence item directly resolves the question without guessing.
- verbatim_excerpt MUST be copied character-for-character (at least 8 characters) from one of the cited evidence items.
- When options are provided, choice MUST be one of the option IDs.
- If unsure or evidence is only tangentially related, return {"matched":false,"choice":null,"answer_text":null,"citation_ids":[],"verbatim_excerpt":null}."#;

const EXTRACT_SYSTEM_PROMPT: &str = r#"Extract durable operator preferences from the operator's reply text.
Return ONLY valid JSON:
{"items": [{"dim": "snake_case_key", "label": "Short Label", "kind": "bool|number|enum", "polarity": "want|avoid|indifferent", "strength": "must|nice", "scope": "session|context|user", "rule_summary": "Concise rule", "quote": "EXACT VERBATIM SUBSTRING FROM OPERATOR REPLY"}]}
Rules:
- Every quote MUST appear verbatim inside the operator reply.
- Return {"items": []} if the reply is purely a one-off answer with no reusable preference."#;

impl LlmProvider for HttpLlmProvider {
    fn match_decision<'a>(&'a self, req: &'a MatchRequest) -> BoxFuture<'a, Result<MatchResponse>> {
        Box::pin(async move {
            let user_prompt = serde_json::to_string_pretty(req)?;
            let val = self.complete_json(MATCH_SYSTEM_PROMPT, &user_prompt).await?;
            let parsed: MatchResponse = serde_json::from_value(val)?;
            Ok(parsed)
        })
    }

    fn extract_preferences<'a>(
        &'a self,
        operator_reply: &'a str,
        project_key: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<serde_json::Value>>> {
        Box::pin(async move {
            let user_prompt = serde_json::json!({
                "project_key": project_key,
                "operator_reply": operator_reply
            })
            .to_string();
            let val = self.complete_json(EXTRACT_SYSTEM_PROMPT, &user_prompt).await?;
            let items = if let Some(arr) = val.as_array() {
                arr.clone()
            } else if let Some(arr) = val.get("items").and_then(|v| v.as_array()) {
                arr.clone()
            } else if let Some(arr) = val.get("preferences").and_then(|v| v.as_array()) {
                arr.clone()
            } else {
                vec![]
            };
            Ok(items)
        })
    }
}

pub fn build_llm_provider(cfg: Option<&LlmConfig>) -> Result<Arc<dyn LlmProvider>> {
    match cfg {
        Some(c) => Ok(Arc::new(HttpLlmProvider::from_config(c)?)),
        None => Ok(Arc::new(NullLlmProvider)),
    }
}
