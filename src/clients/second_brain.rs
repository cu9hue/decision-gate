use crate::config::{read_secret_file, SecondBrainConfig};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecondBrainChunk {
    pub id: String,
    pub note_path: String,
    pub text: String,
}

#[derive(Clone)]
pub struct SecondBrainClient {
    http: reqwest::Client,
    base_url: String,
    reader_token: String,
    capturer_token: Option<String>,
}

impl SecondBrainClient {
    pub fn new(base_url: String, reader_token: String, capturer_token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1500))
            .timeout(Duration::from_millis(2000))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            reader_token,
            capturer_token,
        })
    }

    pub fn from_config(cfg: &SecondBrainConfig) -> Result<Self> {
        let reader_token = match &cfg.reader_token_file {
            Some(f) => read_secret_file(f)?,
            None => std::env::var("SECOND_BRAIN_READER_TOKEN")
                .map_err(|_| anyhow!("missing SECOND_BRAIN_READER_TOKEN"))?,
        };
        let capturer_token = match &cfg.capturer_token_file {
            Some(f) => read_secret_file(f).ok(),
            None => std::env::var("SECOND_BRAIN_CAPTURER_TOKEN").ok(),
        };
        Self::new(cfg.url.clone(), reader_token, capturer_token)
    }

    /// Search second-brain and fetch exact chunk passages for top hits (never relying on snippets alone).
    pub async fn search_chunks(&self, query: &str, limit: usize) -> Result<Vec<SecondBrainChunk>> {
        let resp = self
            .http
            .post(format!("{}/search", self.base_url))
            .bearer_auth(&self.reader_token)
            .json(&serde_json::json!({ "query": query, "limit": limit }))
            .send()
            .await?
            .error_for_status()?;
        let body: serde_json::Value = resp.json().await?;
        let results = body
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();

        let mut chunks = Vec::new();
        for hit in results.into_iter().take(3) {
            let Some(chunk_id) = hit.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let note_path = hit
                .get("note_path")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();

            match self.get_chunk(chunk_id).await {
                Ok(text) if !text.trim().is_empty() => {
                    chunks.push(SecondBrainChunk {
                        id: chunk_id.to_string(),
                        note_path,
                        text,
                    });
                }
                _ => {
                    if let Some(txt) = hit.get("text").and_then(|v| v.as_str()) {
                        chunks.push(SecondBrainChunk {
                            id: chunk_id.to_string(),
                            note_path,
                            text: txt.to_string(),
                        });
                    }
                }
            }
        }
        Ok(chunks)
    }

    /// Reads `{"chunk": {"text": ...}}` matching `second_brain/http_server.py`.
    pub async fn get_chunk(&self, chunk_id: &str) -> Result<String> {
        let resp = self
            .http
            .get(format!("{}/chunks/{}", self.base_url, chunk_id))
            .bearer_auth(&self.reader_token)
            .send()
            .await?
            .error_for_status()?;
        let body: serde_json::Value = resp.json().await?;
        let text = body
            .get("chunk")
            .and_then(|c| c.get("text"))
            .or_else(|| body.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(text)
    }

    /// Explicit inbox capture — matches `second_brain/http_server.py` (`title`, `body`, `source_project`).
    pub async fn capture(
        &self,
        title: &str,
        body: &str,
        source_project: &str,
    ) -> Result<serde_json::Value> {
        let token = self
            .capturer_token
            .as_deref()
            .ok_or_else(|| anyhow!("second_brain capturer token is not configured"))?;
        let resp = self
            .http
            .post(format!("{}/capture", self.base_url))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "title": title,
                "body": body,
                "source_project": source_project,
                "provenance": { "source": "decision-gate" },
                "suggested_tags": ["decision-gate", "preference"],
            }))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await.unwrap_or(serde_json::json!({"ok": true})))
    }
}
