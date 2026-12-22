use crate::config::{read_secret_file, TelegramConfig};
use crate::db::models::{Decision, RuleProposal};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone)]
pub struct TelegramClient {
    http: reqwest::Client,
    poll_http: reqwest::Client,
    api_base_url: String,
    bot_token: String,
    pub allowed_chat_id: i64,
    pub notify_tier1: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub chat_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    pub chat: TelegramChat,
    #[serde(default)]
    pub from: Option<TelegramUser>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub reply_to_message: Option<Box<TelegramMessage>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramCallbackQuery {
    pub id: String,
    pub from: TelegramUser,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub callback_query: Option<TelegramCallbackQuery>,
}

impl TelegramClient {
    pub fn new(
        api_base_url: String,
        bot_token: String,
        allowed_chat_id: i64,
        notify_tier1: bool,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        let poll_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(40))
            .build()?;
        Ok(Self {
            http,
            poll_http,
            api_base_url: api_base_url.trim_end_matches('/').to_string(),
            bot_token,
            allowed_chat_id,
            notify_tier1,
        })
    }

    pub fn from_config(cfg: &TelegramConfig) -> Result<Self> {
        let token = match &cfg.bot_token_file {
            Some(f) => read_secret_file(f)?,
            None => std::env::var("TELEGRAM_BOT_TOKEN")
                .map_err(|_| anyhow!("missing telegram.bot_token_file or TELEGRAM_BOT_TOKEN"))?,
        };
        anyhow::ensure!(!token.trim().is_empty(), "telegram bot token is empty");
        Self::new(
            cfg.api_base_url.clone(),
            token.trim().to_string(),
            cfg.allowed_chat_id,
            cfg.notify_tier1,
        )
    }

    /// Authorize an incoming Telegram update strictly against `allowed_chat_id`.
    /// For positive (1:1 DM) chat IDs, both `chat_id` and `from_user_id` must match.
    pub fn is_authorized(&self, chat_id: i64, from_user_id: Option<i64>) -> bool {
        if chat_id != self.allowed_chat_id {
            return false;
        }
        if self.allowed_chat_id > 0 {
            return from_user_id == Some(self.allowed_chat_id);
        }
        true
    }

    fn redact(&self, s: &str) -> String {
        if self.bot_token.is_empty() {
            s.to_string()
        } else {
            s.replace(&self.bot_token, "<redacted>")
        }
    }

    async fn call_api(&self, client: &reqwest::Client, method: &str, body: &Value) -> Result<Value> {
        let url = format!("{}/bot{}/{}", self.api_base_url, self.bot_token, method);
        let resp = client
            .post(&url)
            .json(body)
            .send()
            .await
            .map_err(|e| anyhow!("telegram {} transport error: {}", method, self.redact(&e.to_string())))?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| anyhow!("telegram {} invalid json (HTTP {}): {}", method, status, e))?;
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let desc = val
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown telegram api error");
            return Err(anyhow!("telegram {} failed (HTTP {}): {}", method, status, desc));
        }
        Ok(val.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn get_me(&self) -> Result<TelegramUser> {
        let res = self.call_api(&self.http, "getMe", &json!({})).await?;
        Ok(serde_json::from_value(res)?)
    }

    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<TelegramUpdate>> {
        let res = self
            .call_api(
                &self.poll_http,
                "getUpdates",
                &json!({
                    "offset": offset,
                    "timeout": timeout_secs,
                    "allowed_updates": ["message", "callback_query"],
                }),
            )
            .await?;
        Ok(serde_json::from_value(res)?)
    }

    pub async fn send_html(
        &self,
        chat_id: i64,
        html_text: &str,
        reply_markup: Option<Value>,
    ) -> Result<i64> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": html_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        if let Some(rm) = reply_markup {
            body["reply_markup"] = rm;
        }
        let res = self.call_api(&self.http, "sendMessage", &body).await?;
        let msg_id = res
            .get("message_id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("telegram sendMessage response missing message_id"))?;
        Ok(msg_id)
    }

    pub async fn edit_html(
        &self,
        chat_id: i64,
        message_id: i64,
        html_text: &str,
        reply_markup: Option<Value>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": html_text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        if let Some(rm) = reply_markup {
            body["reply_markup"] = rm;
        }
        match self.call_api(&self.http, "editMessageText", &body).await {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("message is not modified") => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub async fn answer_callback_query(&self, callback_id: &str, text: Option<&str>) -> Result<()> {
        let mut body = json!({ "callback_query_id": callback_id });
        if let Some(t) = text {
            body["text"] = json!(truncate_chars(t, 180));
        }
        let _ = self.call_api(&self.http, "answerCallbackQuery", &body).await?;
        Ok(())
    }
}

pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut iter = raw.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{}…", collected)
    } else {
        collected
    }
}

/// Format an active Decision Card for Telegram with 1-tap inline option buttons.
pub fn format_decision_card(dec: &Decision) -> (String, Option<Value>) {
    let header_badge = if dec.state == "checkpoint_open" {
        "🟡 <b>Tier 1 Checkpoint</b>"
    } else if dec.tainted {
        "🚨 <b>Tier 2 Decision (tainted)</b>"
    } else {
        "🔴 <b>Tier 2 Decision</b>"
    };

    let mut meta_parts = Vec::new();
    if let Some(ref proj) = dec.project_key {
        meta_parts.push(escape_html(proj));
    }
    if let Some(ref issue) = dec.bloom_issue_key {
        meta_parts.push(escape_html(issue));
    }
    if let Some(ref agent) = dec.apo_agent_id {
        meta_parts.push(format!("@{}", escape_html(agent)));
    }
    let meta_line = if meta_parts.is_empty() {
        format!("<code>{}</code>", escape_html(&dec.id))
    } else {
        format!("{} · <code>{}</code>", meta_parts.join(" · "), escape_html(&dec.id))
    };

    let mut lines = vec![
        format!("{} — {}", header_badge, escape_html(&dec.escalation_reason)),
        meta_line,
        String::new(),
        format!("<b>{}</b>", escape_html(&truncate_chars(&dec.question, 900))),
    ];

    if let Some(ref ctx) = dec.context_summary {
        let trimmed = ctx.trim();
        if !trimmed.is_empty() {
            lines.push(String::new());
            lines.push(escape_html(&truncate_chars(trimmed, 800)));
        }
    }

    if !dec.options.is_empty() {
        lines.push(String::new());
        for (idx, opt) in dec.options.iter().enumerate() {
            let rec = if dec.recommended_option.as_deref() == Some(opt.id.as_str()) {
                " ★"
            } else {
                ""
            };
            match opt.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(desc) => lines.push(format!(
                    "{}. <b>{}</b>{}: {}",
                    idx + 1,
                    escape_html(&truncate_chars(&opt.label, 80)),
                    rec,
                    escape_html(&truncate_chars(desc, 160)),
                )),
                None => lines.push(format!(
                    "{}. <b>{}</b>{}",
                    idx + 1,
                    escape_html(&truncate_chars(&opt.label, 80)),
                    rec,
                )),
            }
        }
    }

    lines.push(String::new());
    if dec.state == "checkpoint_open" {
        lines.push("<i>Reply to this message to override the checkpoint.</i>".to_string());
    } else if dec.options.is_empty() {
        lines.push("<i>Reply to this message with your decision.</i>".to_string());
    } else {
        lines.push("<i>Tap an option below, or reply to this message with custom text.</i>".to_string());
    }

    let markup = if dec.state == "pending_human" && !dec.options.is_empty() {
        let rows: Vec<Value> = dec
            .options
            .iter()
            .enumerate()
            .filter_map(|(idx, opt)| {
                let cb = format!("d:{}:{}", dec.id, idx);
                if cb.len() > 64 {
                    return None;
                }
                let rec = if dec.recommended_option.as_deref() == Some(opt.id.as_str()) {
                    " ★"
                } else {
                    ""
                };
                let label = format!("{}. {}{}", idx + 1, truncate_chars(&opt.label, 42), rec);
                Some(json!([{ "text": label, "callback_data": cb }]))
            })
            .collect();
        if rows.is_empty() {
            None
        } else {
            Some(json!({ "inline_keyboard": rows }))
        }
    } else {
        None
    };

    (lines.join("\n"), markup)
}

/// Format a resolved/overridden Decision Card (clears inline buttons).
pub fn format_decision_resolved(dec: &Decision) -> String {
    let badge = match dec.state.as_str() {
        "overridden" => "⚡ <b>Overridden</b>",
        "canceled" => "🚫 <b>Canceled</b>",
        _ => "✅ <b>Resolved</b>",
    };
    let answer = dec
        .resolution_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(dec.resolution_choice.as_deref())
        .unwrap_or("(no text)");
    let choice_line = match dec.resolution_choice.as_deref() {
        Some(c) if dec.resolution_text.as_deref() != Some(c) => {
            format!("\nChoice: <code>{}</code>", escape_html(c))
        }
        _ => String::new(),
    };
    format!(
        "{} · <code>{}</code>\n\n<b>{}</b>{}\nAnswer: {}",
        badge,
        escape_html(&dec.id),
        escape_html(&truncate_chars(&dec.question, 500)),
        choice_line,
        escape_html(&truncate_chars(answer, 600)),
    )
}

/// Format a Ghost Proposal card with 1-tap Save / Dismiss inline buttons.
pub fn format_proposal_card(prop: &RuleProposal) -> (String, Option<Value>) {
    let scope_str = match prop.context_id.as_deref() {
        Some(ctx) => format!("{}:{}", prop.scope.as_str(), ctx),
        None => prop.scope.as_str().to_string(),
    };
    let text = format!(
        "💡 <b>Ghost Proposal</b> ({}) · <code>{}</code>\n\n<b>{}</b>\n{}\n\nQuote: <i>\"{}\"</i>",
        escape_html(&scope_str),
        escape_html(&prop.id),
        escape_html(&truncate_chars(&prop.label, 80)),
        escape_html(&truncate_chars(&prop.proposed_rule, 500)),
        escape_html(&truncate_chars(&prop.source_quote, 300)),
    );

    let approve_cb = format!("pa:{}", prop.id);
    let dismiss_cb = format!("pd:{}", prop.id);
    let markup = if approve_cb.len() <= 64 && dismiss_cb.len() <= 64 {
        Some(json!({
            "inline_keyboard": [[
                { "text": "✅ Save rule", "callback_data": approve_cb },
                { "text": "✕ Dismiss", "callback_data": dismiss_cb },
            ]]
        }))
    } else {
        None
    };

    (text, markup)
}

pub fn format_proposal_done(prop: &RuleProposal) -> String {
    let badge = match prop.status.as_str() {
        "approved" => "✅ <b>Rule Saved</b>",
        "dismissed" => "✕ <b>Proposal Dismissed</b>",
        other => return format!("Proposal <code>{}</code>: {}", escape_html(&prop.id), escape_html(other)),
    };
    format!(
        "{} · <code>{}</code>\n\n<b>{}</b>\n{}",
        badge,
        escape_html(&prop.id),
        escape_html(&truncate_chars(&prop.label, 80)),
        escape_html(&truncate_chars(&prop.proposed_rule, 400)),
    )
}
