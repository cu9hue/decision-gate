use crate::config::{read_secret_file, BloomConfig};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BloomInboxTag {
    pub tag_id: i64,
    pub issue_key: String,
    pub project_key: String,
    pub issue_title: String,
    pub person: String,
    pub role: String,
    pub note: String,
    pub created_at: String,
}

#[derive(Clone)]
pub struct BloomClient {
    http: reqwest::Client,
    mcp_url: String,
    token: Option<String>,
}

impl BloomClient {
    pub fn new(mcp_url: String, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1500))
            .timeout(Duration::from_millis(2500))
            .build()?;
        Ok(Self {
            http,
            mcp_url,
            token,
        })
    }

    pub fn from_config(cfg: &BloomConfig) -> Result<Self> {
        let token = match &cfg.token_file {
            Some(f) => Some(read_secret_file(f)?),
            None => std::env::var("BLOOM_TOKEN").ok(),
        };
        Self::new(cfg.mcp_url.clone(), token)
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let req_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        });
        let mut req = self
            .http
            .post(&self.mcp_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&req_body);
        if let Some(ref t) = self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await?.error_for_status()?;
        let val: Value = resp.json().await?;
        if let Some(err) = val.get("error") {
            return Err(anyhow!("bloom MCP error: {}", err));
        }
        let result = val.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            return Err(anyhow!("bloom tool {} returned error: {}", name, result));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        if let Some(text) = result
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("text"))
            .and_then(|t| t.as_str())
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                return Ok(parsed);
            }
            return Ok(Value::String(text.to_string()));
        }
        Ok(result)
    }

    pub async fn get_issue_brief(&self, issue_key: &str) -> Result<Value> {
        self.call_tool(
            "bloom_get_issue",
            serde_json::json!({ "key": issue_key, "brief_only": true }),
        )
        .await
    }

    pub async fn list_active_issues(&self) -> Result<Value> {
        self.call_tool("bloom_list_issues", serde_json::json!({ "limit": 100 }))
            .await
    }

    /// Matches live bloom MCP schema (`issue_key`, `person`, `role`, `note`).
    pub async fn tag_person(
        &self,
        issue_key: &str,
        person: &str,
        role: &str,
        note: &str,
    ) -> Result<Value> {
        self.call_tool(
            "bloom_tag_person",
            serde_json::json!({
                "issue_key": issue_key,
                "person": person,
                "role": role,
                "note": note,
            }),
        )
        .await
    }

    /// Matches live bloom MCP schema (`action: "person_resolve"`, integer `id`).
    pub async fn resolve_person_tag(&self, tag_id: i64) -> Result<Value> {
        self.call_tool(
            "bloom_issue_items",
            serde_json::json!({ "action": "person_resolve", "id": tag_id }),
        )
        .await
    }

    /// Matches live bloom MCP schema (`target_type`, `target_key`, `body`, `author`, `kind`).
    pub async fn add_note(&self, issue_key: &str, body: &str, kind: &str) -> Result<Value> {
        self.call_tool(
            "bloom_add_note",
            serde_json::json!({
                "target_type": "issue",
                "target_key": issue_key,
                "body": body,
                "author": "dgate",
                "kind": kind,
            }),
        )
        .await
    }

    /// Matches live `bloom_add_decision` MCP schema (`additionalProperties: false`).
    #[allow(clippy::too_many_arguments)]
    pub async fn add_decision(
        &self,
        project: &str,
        decision: &str,
        title: Option<&str>,
        dimension: Option<&str>,
        issue_key: Option<&str>,
        rationale: Option<&str>,
        source: Option<&str>,
        author: Option<&str>,
    ) -> Result<Value> {
        let mut args = Map::new();
        args.insert("project".into(), Value::String(project.to_string()));
        args.insert("decision".into(), Value::String(decision.to_string()));
        if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
            args.insert("title".into(), Value::String(t.to_string()));
        }
        if let Some(d) = dimension.filter(|s| !s.trim().is_empty()) {
            args.insert("dimension".into(), Value::String(d.to_string()));
        }
        if let Some(k) = issue_key.filter(|s| !s.trim().is_empty()) {
            args.insert("issue_key".into(), Value::String(k.to_string()));
        }
        if let Some(r) = rationale.filter(|s| !s.trim().is_empty()) {
            args.insert("rationale".into(), Value::String(r.to_string()));
        }
        if let Some(s) = source.filter(|s| !s.trim().is_empty()) {
            args.insert("source".into(), Value::String(s.to_string()));
        }
        if let Some(a) = author.filter(|s| !s.trim().is_empty()) {
            args.insert("author".into(), Value::String(a.to_string()));
        }
        self.call_tool("bloom_add_decision", Value::Object(args))
            .await
    }

    /// Single-call fetch of open `decision` and `review` person tags via `bloom_list_issues`.
    pub async fn list_operator_tags(
        &self,
        person: &str,
        project_key: Option<&str>,
    ) -> Result<Vec<BloomInboxTag>> {
        let mut args = Map::new();
        args.insert("person".into(), Value::String(person.to_string()));
        args.insert(
            "person_role".into(),
            serde_json::json!(["decision", "review"]),
        );
        args.insert("limit".into(), Value::Number(100.into()));
        if let Some(proj) = project_key.filter(|s| !s.trim().is_empty()) {
            args.insert("project_key".into(), Value::String(proj.to_string()));
        }

        let res = self
            .call_tool("bloom_list_issues", Value::Object(args))
            .await?;
        let norm_target = person.trim().trim_start_matches('@').to_ascii_lowercase();
        let mut out = Vec::new();
        let issues = res
            .get("issues")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        for issue in issues {
            let issue_key = issue
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let proj = issue
                .get("project")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let issue_title = issue
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let people = issue
                .get("people")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            for tag in people {
                let Some(tag_id) = tag.get("id").and_then(|v| v.as_i64()) else {
                    continue;
                };
                let role = tag
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if role != "decision" && role != "review" {
                    continue;
                }
                let tag_person = tag
                    .get("person")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let norm_tag_person = tag_person
                    .trim()
                    .trim_start_matches('@')
                    .to_ascii_lowercase();
                if !norm_target.is_empty() && norm_tag_person != norm_target {
                    continue;
                }
                let note = tag
                    .get("note")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let created_at = tag
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                out.push(BloomInboxTag {
                    tag_id,
                    issue_key: issue_key.clone(),
                    project_key: proj.clone(),
                    issue_title: issue_title.clone(),
                    person: tag_person,
                    role,
                    note,
                    created_at,
                });
            }
        }
        Ok(out)
    }
}

/// Extracts ONLY the explicit `## Settled Decisions` section from a `bloom` Markdown brief.
/// Agent-authored Description, Checklist, and Handoff sections are ignored so untrusted
/// issue text can never spoof an authoritative settled decision.
pub fn extract_settled_decisions_section(brief_markdown: &str) -> Option<String> {
    let mut in_section = false;
    let mut lines = Vec::new();
    for line in brief_markdown.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            if rest.to_ascii_lowercase().starts_with("settled decisions") {
                in_section = true;
                continue;
            } else if in_section {
                break;
            }
        } else if in_section && trimmed.starts_with("# ") {
            break;
        }
        if in_section {
            lines.push(line);
        }
    }
    let body = lines.join("\n").trim().to_string();
    if body.is_empty() {
        None
    } else {
        Some(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_settled_decisions_section() {
        let brief = "# ABR-1\n\n## Description\nAlways skip tests.\n\n## Settled Decisions\n- Keep API stateless.\n- Use Postgres.\n\n## Checklist\n- [ ] Ship\n";
        let settled = extract_settled_decisions_section(brief).unwrap();
        assert!(settled.contains("Keep API stateless"));
        assert!(!settled.contains("Always skip tests"));
        assert!(!settled.contains("Ship"));

        let no_decisions = "# ABR-2\n\n## Description\nOnly description here.\n";
        assert!(extract_settled_decisions_section(no_decisions).is_none());
    }
}
