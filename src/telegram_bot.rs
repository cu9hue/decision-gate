use crate::clients::telegram::{
    escape_html, format_decision_card, format_decision_resolved, format_proposal_done,
    TelegramCallbackQuery, TelegramClient, TelegramMessage, TelegramUpdate,
};
use crate::gate::DecisionGate;
use crate::taste::promoter::ApproveProposalOverrides;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

const OFFSET_META_KEY: &str = "telegram_update_offset";

#[derive(Clone)]
pub struct TelegramBotWorker {
    pub tg: TelegramClient,
    pub gate: Arc<DecisionGate>,
}

impl TelegramBotWorker {
    pub fn new(tg: TelegramClient, gate: Arc<DecisionGate>) -> Self {
        Self { tg, gate }
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            match self.tg.get_me().await {
                Ok(me) => info!(
                    bot_id = me.id,
                    username = me.username.as_deref().unwrap_or("unknown"),
                    allowed_chat_id = self.tg.allowed_chat_id,
                    "telegram bot polling started"
                ),
                Err(e) => warn!(error = %e, "telegram getMe failed on startup; will retry polling"),
            }

            let mut backoff_secs = 2_u64;
            loop {
                let offset = self.gate.db.get_meta_i64(OFFSET_META_KEY).unwrap_or(0);
                match self.tg.get_updates(offset, 25).await {
                    Ok(updates) => {
                        backoff_secs = 2;
                        for upd in updates {
                            let next_offset = upd.update_id + 1;
                            let _ = self.gate.db.set_meta_i64(OFFSET_META_KEY, next_offset);
                            self.process_update(upd).await;
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_secs, "telegram getUpdates failed");
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(60);
                    }
                }
            }
        })
    }

    pub async fn process_update(&self, update: TelegramUpdate) {
        if let Some(cb) = update.callback_query {
            self.handle_callback(cb).await;
            return;
        }
        if let Some(msg) = update.message {
            self.handle_message(msg).await;
        }
    }

    async fn handle_callback(&self, cb: TelegramCallbackQuery) {
        let Some(ref msg) = cb.message else {
            return;
        };
        if !self.tg.is_authorized(msg.chat.id, Some(cb.from.id)) {
            warn!(
                chat_id = msg.chat.id,
                from_id = cb.from.id,
                "rejected unauthorized telegram callback"
            );
            return;
        }
        let Some(data) = cb.data.as_deref() else {
            return;
        };

        if let Some(rest) = data.strip_prefix("d:") {
            let mut parts = rest.rsplitn(2, ':');
            let idx_str = parts.next();
            let dec_id = parts.next();
            let (Some(dec_id), Some(Ok(opt_idx))) = (dec_id, idx_str.map(|s| s.parse::<usize>())) else {
                let _ = self.tg.answer_callback_query(&cb.id, Some("Invalid option")).await;
                return;
            };
            self.handle_decision_tap(&cb.id, msg.chat.id, msg.message_id, dec_id, opt_idx)
                .await;
            return;
        }

        if let Some(prop_id) = data.strip_prefix("pa:") {
            match self
                .gate
                .approve_ghost_proposal(prop_id, &ApproveProposalOverrides::default())
                .await
            {
                Ok(prop) => {
                    let _ = self.tg.answer_callback_query(&cb.id, Some("Rule saved")).await;
                    let _ = self
                        .tg
                        .edit_html(
                            msg.chat.id,
                            msg.message_id,
                            &format_proposal_done(&prop),
                            Some(json!({ "inline_keyboard": [] })),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, Some(&format!("Could not approve: {}", e)))
                        .await;
                    if let Ok(Some(prop)) = self.gate.db.get_proposal(prop_id) {
                        if prop.status != "pending" {
                            let _ = self
                                .tg
                                .edit_html(
                                    msg.chat.id,
                                    msg.message_id,
                                    &format_proposal_done(&prop),
                                    Some(json!({ "inline_keyboard": [] })),
                                )
                                .await;
                        }
                    }
                }
            }
            return;
        }

        if let Some(prop_id) = data.strip_prefix("pd:") {
            match self.gate.dismiss_ghost_proposal(prop_id) {
                Ok(prop) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, Some("Proposal dismissed"))
                        .await;
                    let _ = self
                        .tg
                        .edit_html(
                            msg.chat.id,
                            msg.message_id,
                            &format_proposal_done(&prop),
                            Some(json!({ "inline_keyboard": [] })),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, Some(&format!("Could not dismiss: {}", e)))
                        .await;
                    if let Ok(Some(prop)) = self.gate.db.get_proposal(prop_id) {
                        if prop.status != "pending" {
                            let _ = self
                                .tg
                                .edit_html(
                                    msg.chat.id,
                                    msg.message_id,
                                    &format_proposal_done(&prop),
                                    Some(json!({ "inline_keyboard": [] })),
                                )
                                .await;
                        }
                    }
                }
            }
            return;
        }

        let _ = self.tg.answer_callback_query(&cb.id, Some("Unknown action")).await;
    }

    async fn handle_decision_tap(
        &self,
        cb_id: &str,
        chat_id: i64,
        message_id: i64,
        dec_id: &str,
        opt_idx: usize,
    ) {
        let dec = match self.gate.db.get_decision(dec_id) {
            Ok(Some(d)) => d,
            Ok(None) => {
                let _ = self.tg.answer_callback_query(cb_id, Some("Decision not found")).await;
                return;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .answer_callback_query(cb_id, Some(&format!("DB error: {}", e)))
                    .await;
                return;
            }
        };

        if dec.state != "pending_human" {
            let _ = self
                .tg
                .answer_callback_query(cb_id, Some(&format!("Already {}", dec.state)))
                .await;
            let _ = self
                .tg
                .edit_html(
                    chat_id,
                    message_id,
                    &format_decision_resolved(&dec),
                    Some(json!({ "inline_keyboard": [] })),
                )
                .await;
            return;
        }

        let Some(opt) = dec.options.get(opt_idx) else {
            let _ = self.tg.answer_callback_query(cb_id, Some("Option out of range")).await;
            return;
        };

        // Pass empty reply_text on option taps so untrusted agent option labels never enter extraction.
        match self
            .gate
            .resolve_or_override(
                &dec.id,
                dec.version,
                false,
                Some(opt.id.clone()),
                String::new(),
                false,
            )
            .await
        {
            Ok(res) => {
                let _ = self
                    .tg
                    .answer_callback_query(cb_id, Some(&format!("Selected: {}", opt.label)))
                    .await;
                let _ = self
                    .tg
                    .edit_html(
                        chat_id,
                        message_id,
                        &format_decision_resolved(&res.decision),
                        Some(json!({ "inline_keyboard": [] })),
                    )
                    .await;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .answer_callback_query(cb_id, Some(&format!("Failed: {}", e)))
                    .await;
                if let Ok(Some(latest)) = self.gate.db.get_decision(dec_id) {
                    if latest.state != "pending_human" {
                        let _ = self
                            .tg
                            .edit_html(
                                chat_id,
                                message_id,
                                &format_decision_resolved(&latest),
                                Some(json!({ "inline_keyboard": [] })),
                            )
                            .await;
                    }
                }
            }
        }
    }

    async fn handle_message(&self, msg: TelegramMessage) {
        let from_id = msg.from.as_ref().map(|u| u.id);
        if !self.tg.is_authorized(msg.chat.id, from_id) {
            warn!(
                chat_id = msg.chat.id,
                from_id = ?from_id,
                "rejected unauthorized telegram message"
            );
            return;
        }
        let Some(raw_text) = msg.text.as_deref() else {
            return;
        };
        let text = raw_text.trim();
        if text.is_empty() {
            return;
        }

        // Reply-to-message resolves a pending decision or overrides an open checkpoint.
        if let Some(ref reply) = msg.reply_to_message {
            if let Ok(Some((kind, entity_id))) = self
                .gate
                .db
                .lookup_telegram_entity(msg.chat.id, reply.message_id)
            {
                if kind == "decision" {
                    self.handle_decision_text_reply(msg.chat.id, reply.message_id, &entity_id, text)
                        .await;
                    return;
                }
            }
        }

        let cmd = text.split_whitespace().next().unwrap_or("");
        let cmd_base = cmd.split('@').next().unwrap_or(cmd);
        match cmd_base {
            "/start" | "/help" => {
                let help = "<b>dgate Telegram Bot</b>\n\n\
                    Commands:\n\
                    /inbox — send interactive cards for pending decisions\n\
                    /status — pending counts and fleet health\n\
                    /halt &lt;scope&gt; — halt an APO scope (e.g. <code>all</code> or <code>agent:worker</code>)\n\
                    /resume &lt;scope&gt; — resume a halted APO scope\n\n\
                    <i>Tap an option button on any card, or reply directly to a card with free-form text.</i>";
                let _ = self.tg.send_html(msg.chat.id, help, None).await;
            }
            "/inbox" => self.handle_inbox_cmd(msg.chat.id).await,
            "/status" => self.handle_status_cmd(msg.chat.id).await,
            "/halt" => {
                let arg = text.strip_prefix(cmd).unwrap_or("").trim();
                self.handle_halt_cmd(msg.chat.id, arg).await;
            }
            "/resume" => {
                let arg = text.strip_prefix(cmd).unwrap_or("").trim();
                self.handle_resume_cmd(msg.chat.id, arg).await;
            }
            _ => {
                let _ = self
                    .tg
                    .send_html(
                        msg.chat.id,
                        "Reply directly to a decision card to answer it, or run /inbox.",
                        None,
                    )
                    .await;
            }
        }
    }

    async fn handle_decision_text_reply(
        &self,
        chat_id: i64,
        card_msg_id: i64,
        dec_id: &str,
        text: &str,
    ) {
        let dec = match self.gate.db.get_decision(dec_id) {
            Ok(Some(d)) => d,
            Ok(None) => {
                let _ = self.tg.send_html(chat_id, "Decision not found.", None).await;
                return;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .send_html(chat_id, &format!("DB error: {}", escape_html(&e.to_string())), None)
                    .await;
                return;
            }
        };

        let (is_override, choice) = match dec.state.as_str() {
            "pending_human" => (false, None),
            "checkpoint_open" => (true, Some("override".to_string())),
            other => {
                let _ = self
                    .tg
                    .send_html(
                        chat_id,
                        &format!(
                            "Decision <code>{}</code> is already <b>{}</b>.",
                            escape_html(&dec.id),
                            escape_html(other)
                        ),
                        None,
                    )
                    .await;
                return;
            }
        };

        match self
            .gate
            .resolve_or_override(
                &dec.id,
                dec.version,
                is_override,
                choice,
                text.to_string(),
                false,
            )
            .await
        {
            Ok(res) => {
                let _ = self
                    .tg
                    .edit_html(
                        chat_id,
                        card_msg_id,
                        &format_decision_resolved(&res.decision),
                        Some(json!({ "inline_keyboard": [] })),
                    )
                    .await;
                let suffix = if res.proposals.is_empty() {
                    String::new()
                } else {
                    format!(" ({} Ghost Proposal queued)", res.proposals.len())
                };
                let verb = if is_override { "Overridden" } else { "Resolved" };
                let _ = self
                    .tg
                    .send_html(
                        chat_id,
                        &format!(
                            "✅ {} <code>{}</code>{}",
                            verb,
                            escape_html(&dec.id),
                            suffix
                        ),
                        None,
                    )
                    .await;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .send_html(
                        chat_id,
                        &format!("Failed to resolve: {}", escape_html(&e.to_string())),
                        None,
                    )
                    .await;
            }
        }
    }

    async fn handle_inbox_cmd(&self, chat_id: i64) {
        let decisions = self
            .gate
            .db
            .list_decisions(Some(&["pending_human"]), None, 20)
            .unwrap_or_default();
        let proposals = self
            .gate
            .db
            .list_proposals(Some("pending"), 20)
            .unwrap_or_default();
        let tracked_tags: std::collections::HashSet<i64> = decisions
            .iter()
            .filter_map(|d| d.bloom_tag_id.as_deref().and_then(|s| s.parse::<i64>().ok()))
            .collect();
        let bloom_tags = match &self.gate.bloom {
            Some(b) => b
                .list_operator_tags(&self.gate.config.server.operator_handle, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|t| !tracked_tags.contains(&t.tag_id) && !t.note.starts_with("[dgate "))
                .collect::<Vec<_>>(),
            None => vec![],
        };

        if decisions.is_empty() && bloom_tags.is_empty() {
            let mut text = "✅ <b>Inbox clear</b> — 0 pending Tier-2 decisions.".to_string();
            if !proposals.is_empty() {
                text.push_str(&format!("\n💡 {} pending Ghost Proposal(s).", proposals.len()));
            }
            let _ = self.tg.send_html(chat_id, &text, None).await;
            return;
        }

        for dec in decisions {
            let (html, markup) = format_decision_card(&dec);
            if let Ok(msg_id) = self.tg.send_html(chat_id, &html, markup).await {
                let _ = self
                    .gate
                    .db
                    .record_telegram_message("decision", &dec.id, chat_id, msg_id);
            }
        }

        if !bloom_tags.is_empty() {
            let mut lines = vec![format!(
                "🌸 <b>Bloom tags waiting ({})</b>",
                bloom_tags.len()
            )];
            for t in bloom_tags.iter().take(10) {
                let note = if t.note.trim().is_empty() {
                    t.issue_title.as_str()
                } else {
                    t.note.as_str()
                };
                lines.push(format!(
                    "• <code>{}</code> ({}) — {}",
                    escape_html(&t.issue_key),
                    escape_html(&t.role),
                    escape_html(&crate::clients::telegram::truncate_chars(note, 140)),
                ));
            }
            let _ = self.tg.send_html(chat_id, &lines.join("\n"), None).await;
        }
    }

    async fn handle_status_cmd(&self, chat_id: i64) {
        let pending_dec = self
            .gate
            .db
            .list_decisions(Some(&["pending_human"]), None, 200)
            .map(|v| v.len())
            .unwrap_or(0);
        let checkpoints = self
            .gate
            .db
            .list_decisions(Some(&["checkpoint_open"]), None, 200)
            .map(|v| v.len())
            .unwrap_or(0);
        let pending_prop = self
            .gate
            .db
            .list_proposals(Some("pending"), 200)
            .map(|v| v.len())
            .unwrap_or(0);
        let (outbox_pending, outbox_dlq) = self.gate.db.outbox_counts().unwrap_or((0, 0));

        let mut lines = vec![
            "<b>dgate status</b>".to_string(),
            format!("• Pending Tier-2 decisions: <b>{}</b>", pending_dec),
            format!("• Open Tier-1 checkpoints: <b>{}</b>", checkpoints),
            format!("• Pending Ghost Proposals: <b>{}</b>", pending_prop),
            format!("• Outbox: {} pending, {} dead-letter", outbox_pending, outbox_dlq),
        ];

        if let Some(ref apo) = self.gate.apo {
            let halts = apo.cached_halts();
            let peers = apo.cached_peers();
            lines.push(format!("• APO peers: {}, active halts: {}", peers.len(), halts.len()));
        }

        let _ = self.tg.send_html(chat_id, &lines.join("\n"), None).await;
    }

    async fn handle_halt_cmd(&self, chat_id: i64, scope: &str) {
        if scope.is_empty() {
            let _ = self
                .tg
                .send_html(chat_id, "Usage: <code>/halt all</code> or <code>/halt agent:&lt;id&gt;</code>", None)
                .await;
            return;
        }
        let Some(ref apo) = self.gate.apo else {
            let _ = self.tg.send_html(chat_id, "APO client is not configured.", None).await;
            return;
        };
        match apo.halt(scope, "Halted from Telegram").await {
            Ok(_) => {
                self.gate.db.emit_external_event(
                    "radar_changed",
                    scope,
                    "human",
                    json!({ "action": "halt", "scope": scope }),
                );
                let _ = self
                    .tg
                    .send_html(chat_id, &format!("🛑 Halted <code>{}</code>.", escape_html(scope)), None)
                    .await;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .send_html(chat_id, &format!("Halt failed: {}", escape_html(&e.to_string())), None)
                    .await;
            }
        }
    }

    async fn handle_resume_cmd(&self, chat_id: i64, scope: &str) {
        if scope.is_empty() {
            let _ = self
                .tg
                .send_html(chat_id, "Usage: <code>/resume all</code> or <code>/resume agent:&lt;id&gt;</code>", None)
                .await;
            return;
        }
        let Some(ref apo) = self.gate.apo else {
            let _ = self.tg.send_html(chat_id, "APO client is not configured.", None).await;
            return;
        };
        match apo.resume(scope).await {
            Ok(_) => {
                self.gate.db.emit_external_event(
                    "radar_changed",
                    scope,
                    "human",
                    json!({ "action": "resume", "scope": scope }),
                );
                let _ = self
                    .tg
                    .send_html(chat_id, &format!("▶️ Resumed <code>{}</code>.", escape_html(scope)), None)
                    .await;
            }
            Err(e) => {
                let _ = self
                    .tg
                    .send_html(chat_id, &format!("Resume failed: {}", escape_html(&e.to_string())), None)
                    .await;
            }
        }
    }
}
