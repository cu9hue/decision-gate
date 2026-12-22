use crate::clients::apo::ApoClient;
use crate::clients::bloom::BloomClient;
use crate::clients::second_brain::SecondBrainClient;
use crate::clients::telegram::{
    format_decision_card, format_decision_resolved, format_proposal_card, format_proposal_done,
    TelegramClient,
};
use crate::db::models::OutboxItem;
use crate::db::Database;
use anyhow::{anyhow, Result};
use std::time::Duration;
use tracing::{info, warn};

const MAX_OUTBOX_ATTEMPTS: i64 = 12;

#[derive(Clone)]
pub struct OutboxWorker {
    pub db: Database,
    pub apo: Option<ApoClient>,
    pub bloom: Option<BloomClient>,
    pub second_brain: Option<SecondBrainClient>,
    pub telegram: Option<TelegramClient>,
}

impl OutboxWorker {
    pub async fn process_once(&self) -> Result<usize> {
        let items = self.db.claim_due_outbox(20)?;
        let count = items.len();
        for item in items {
            match self.dispatch_item(&item).await {
                Ok(()) => {
                    if let Err(e) = self.db.mark_outbox_done(item.id) {
                        warn!(outbox_id = item.id, error = %e, "failed marking outbox done");
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    warn!(
                        outbox_id = item.id,
                        target = %item.target_system,
                        action = %item.action,
                        attempts = item.attempts + 1,
                        error = %msg,
                        "outbox dispatch failed"
                    );
                    if let Err(e) = self.db.mark_outbox_retry(
                        item.id,
                        item.attempts + 1,
                        &msg,
                        MAX_OUTBOX_ATTEMPTS,
                    ) {
                        warn!(outbox_id = item.id, error = %e, "failed scheduling outbox retry");
                    }
                }
            }
        }
        Ok(count)
    }

    async fn dispatch_item(&self, item: &OutboxItem) -> Result<()> {
        match (item.target_system.as_str(), item.action.as_str()) {
            ("apo", "deliver_resolution") => {
                let apo = self
                    .apo
                    .as_ref()
                    .ok_or_else(|| anyhow!("apo client not configured"))?;
                let to_agent = item.payload["to_agent_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing to_agent_id"))?;
                let decision_id = item.payload["decision_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing decision_id"))?;
                let reply_text = item.payload["reply_text"].as_str().unwrap_or("");
                let thread_id = item.payload["thread_id"].as_str();
                apo.deliver_decision_resolution(
                    to_agent,
                    decision_id,
                    reply_text,
                    &item.payload,
                    thread_id,
                )
                .await?;
                Ok(())
            }
            ("bloom", "tag_issue") => {
                let bloom = self
                    .bloom
                    .as_ref()
                    .ok_or_else(|| anyhow!("bloom client not configured"))?;
                let decision_id = item.payload["decision_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing decision_id"))?;
                // Skip tagging if the decision was already resolved before the tag landed.
                if let Ok(Some(dec)) = self.db.get_decision(decision_id) {
                    if dec.state != "pending_human" {
                        return Ok(());
                    }
                }
                let issue_key = item.payload["issue_key"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing issue_key"))?;
                let person = item.payload["person"].as_str().unwrap_or("@operator");
                let role = item.payload["role"].as_str().unwrap_or("decision");
                let note = item.payload["note"].as_str().unwrap_or("");
                let res = bloom.tag_person(issue_key, person, role, note).await?;
                if let Some(tag_id) = res
                    .get("id")
                    .or_else(|| res.get("tag_id"))
                    .or_else(|| res.get("person_tag").and_then(|p| p.get("id")))
                    .and_then(|v| {
                        v.as_i64()
                            .map(|n| n.to_string())
                            .or_else(|| v.as_str().map(|s| s.to_string()))
                    })
                {
                    let _ = self.db.set_decision_bloom_tag(decision_id, &tag_id);
                }
                Ok(())
            }
            ("bloom", "untag_issue") => {
                let bloom = self
                    .bloom
                    .as_ref()
                    .ok_or_else(|| anyhow!("bloom client not configured"))?;
                let raw_tag_id = if let Some(tid) = item.payload["tag_id"].as_str() {
                    Some(tid.to_string())
                } else if let Some(dec_id) = item.payload["decision_id"].as_str() {
                    self.db
                        .get_decision(dec_id)?
                        .and_then(|d| d.bloom_tag_id)
                } else {
                    None
                };

                // If `tag_issue` was skipped because decision resolved early, nothing to untag.
                let Some(tag_str) = raw_tag_id else {
                    return Ok(());
                };
                let tag_int = tag_str
                    .parse::<i64>()
                    .map_err(|_| anyhow!("bloom tag id '{}' is not a valid integer", tag_str))?;
                bloom.resolve_person_tag(tag_int).await?;
                Ok(())
            }
            ("bloom", "add_note") => {
                let bloom = self
                    .bloom
                    .as_ref()
                    .ok_or_else(|| anyhow!("bloom client not configured"))?;
                let issue_key = item.payload["issue_key"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing issue_key"))?;
                let body = item.payload["body"].as_str().unwrap_or("");
                let kind = item.payload["kind"].as_str().unwrap_or("comment");
                bloom.add_note(issue_key, body, kind).await?;
                Ok(())
            }
            ("bloom", "add_decision") => {
                let bloom = self
                    .bloom
                    .as_ref()
                    .ok_or_else(|| anyhow!("bloom client not configured"))?;
                let project = item.payload["project"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing project"))?;
                let decision = item.payload["decision"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing decision"))?;
                let title = item.payload["title"].as_str();
                let dimension = item.payload["dimension"].as_str();
                let issue_key = item.payload["issue_key"].as_str();
                let rationale = item.payload["rationale"].as_str();
                let source = item.payload["source"].as_str();
                let author = item.payload["author"].as_str();
                bloom
                    .add_decision(
                        project, decision, title, dimension, issue_key, rationale, source, author,
                    )
                    .await?;
                Ok(())
            }
            ("second_brain", "capture") => {
                let sb = self
                    .second_brain
                    .as_ref()
                    .ok_or_else(|| anyhow!("second_brain client not configured"))?;
                let title = item.payload["title"].as_str().unwrap_or("Decision Rule");
                let body = item.payload["body"].as_str().unwrap_or("");
                let source_project = item.payload["source_project"]
                    .as_str()
                    .unwrap_or("decision-gate");
                sb.capture(title, body, source_project).await?;
                Ok(())
            }
            ("telegram", "notify_decision") => {
                let tg = self
                    .telegram
                    .as_ref()
                    .ok_or_else(|| anyhow!("telegram client not configured"))?;
                let decision_id = item.payload["decision_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing decision_id"))?;
                let Some(dec) = self.db.get_decision(decision_id)? else {
                    return Ok(());
                };
                if dec.state != "pending_human" && dec.state != "checkpoint_open" {
                    return Ok(());
                }
                if self.db.get_telegram_message("decision", decision_id)?.is_some() {
                    return Ok(());
                }
                let (html, markup) = format_decision_card(&dec);
                let msg_id = tg.send_html(tg.allowed_chat_id, &html, markup).await?;
                let _ = self
                    .db
                    .record_telegram_message("decision", decision_id, tg.allowed_chat_id, msg_id);
                Ok(())
            }
            ("telegram", "mark_resolved") => {
                let tg = self
                    .telegram
                    .as_ref()
                    .ok_or_else(|| anyhow!("telegram client not configured"))?;
                let decision_id = item.payload["decision_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing decision_id"))?;
                let Some((chat_id, msg_id)) = self.db.get_telegram_message("decision", decision_id)? else {
                    return Ok(());
                };
                let Some(dec) = self.db.get_decision(decision_id)? else {
                    return Ok(());
                };
                let html = format_decision_resolved(&dec);
                tg.edit_html(
                    chat_id,
                    msg_id,
                    &html,
                    Some(serde_json::json!({ "inline_keyboard": [] })),
                )
                .await?;
                Ok(())
            }
            ("telegram", "notify_proposal") => {
                let tg = self
                    .telegram
                    .as_ref()
                    .ok_or_else(|| anyhow!("telegram client not configured"))?;
                let proposal_id = item.payload["proposal_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing proposal_id"))?;
                let Some(prop) = self.db.get_proposal(proposal_id)? else {
                    return Ok(());
                };
                if prop.status != "pending" {
                    return Ok(());
                }
                if self.db.get_telegram_message("proposal", proposal_id)?.is_some() {
                    return Ok(());
                }
                let (html, markup) = format_proposal_card(&prop);
                let msg_id = tg.send_html(tg.allowed_chat_id, &html, markup).await?;
                let _ = self
                    .db
                    .record_telegram_message("proposal", proposal_id, tg.allowed_chat_id, msg_id);
                Ok(())
            }
            ("telegram", "mark_proposal_done") => {
                let tg = self
                    .telegram
                    .as_ref()
                    .ok_or_else(|| anyhow!("telegram client not configured"))?;
                let proposal_id = item.payload["proposal_id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing proposal_id"))?;
                let Some((chat_id, msg_id)) = self.db.get_telegram_message("proposal", proposal_id)? else {
                    return Ok(());
                };
                let Some(prop) = self.db.get_proposal(proposal_id)? else {
                    return Ok(());
                };
                let html = format_proposal_done(&prop);
                tg.edit_html(
                    chat_id,
                    msg_id,
                    &html,
                    Some(serde_json::json!({ "inline_keyboard": [] })),
                )
                .await?;
                Ok(())
            }
            (sys, act) => Err(anyhow!("unsupported outbox target/action: {}/{}", sys, act)),
        }
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if let Ok(recovered) = self.db.recover_inflight_outbox() {
                if recovered > 0 {
                    info!(recovered, "recovered in-flight outbox entries on startup");
                }
            }
            loop {
                let _ = self.process_once().await;
                tokio::time::sleep(Duration::from_millis(750)).await;
            }
        })
    }
}
