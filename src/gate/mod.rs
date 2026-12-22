pub mod risk;

use crate::clients::apo::ApoClient;
use crate::clients::bloom::{extract_settled_decisions_section, BloomClient};
use crate::clients::second_brain::SecondBrainClient;
use crate::config::Config;
use crate::db::models::*;
use crate::db::{new_id, now_ms, Database};
use crate::gate::risk::{classify_risk, RiskInputs};
use crate::llm::{EvidenceItem, LlmProvider, MatchRequest};
use crate::taste::grounding::verify_quote;
use crate::taste::promoter::{
    approve_proposal, queue_proposals_from_operator_reply, ApproveProposalOverrides,
};
use crate::taste::resolve_effective_rules;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskDecisionRequest {
    pub question: String,
    pub reversible: bool,
    pub blast_radius: String,
    pub external_visibility: bool,
    #[serde(default)]
    pub project_key: Option<String>,
    #[serde(default)]
    pub bloom_issue_key: Option<String>,
    #[serde(default)]
    pub apo_agent_id: Option<String>,
    #[serde(default)]
    pub apo_thread_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub requested_tier: Option<u8>,
    #[serde(default)]
    pub options: Vec<DecisionOption>,
    #[serde(default)]
    pub recommended_option: Option<String>,
    #[serde(default)]
    pub context_summary: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub client_req_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskDecisionResponse {
    pub decision_id: String,
    pub risk_tier: u8,
    pub escalation_reason: String,
    pub state: String,
    /// "proceed" | "proceed_with_checkpoint" | "wait" | "override" | "canceled"
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ResolutionSummary>,
    pub degraded_sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionSummary {
    pub choice: Option<String>,
    pub text: Option<String>,
    pub source: Option<String>,
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveDecisionResponse {
    pub decision: Decision,
    pub proposals: Vec<RuleProposal>,
}

#[derive(Clone)]
pub struct DecisionGate {
    pub db: Database,
    pub config: Arc<Config>,
    pub llm: Arc<dyn LlmProvider>,
    pub apo: Option<ApoClient>,
    pub bloom: Option<BloomClient>,
    pub second_brain: Option<SecondBrainClient>,
}

fn hash_ask_request(req: &AskDecisionRequest) -> String {
    let mut hasher = Sha256::new();
    let canonical = serde_json::json!({
        "question": req.question.trim(),
        "reversible": req.reversible,
        "blast_radius": req.blast_radius.trim().to_ascii_lowercase(),
        "external_visibility": req.external_visibility,
        "project_key": req.project_key,
        "bloom_issue_key": req.bloom_issue_key,
        "requested_tier": req.requested_tier,
        "options": req.options,
    });
    hasher.update(canonical.to_string().as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

impl DecisionGate {
    pub fn new(
        db: Database,
        config: Config,
        llm: Arc<dyn LlmProvider>,
        apo: Option<ApoClient>,
        bloom: Option<BloomClient>,
        second_brain: Option<SecondBrainClient>,
    ) -> Self {
        Self {
            db,
            config: Arc::new(config),
            llm,
            apo,
            bloom,
            second_brain,
        }
    }

    pub async fn ask_decision(&self, req: AskDecisionRequest) -> Result<AskDecisionResponse, DgateError> {
        if req.question.trim().is_empty() {
            return Err(DgateError::BadRequest("question cannot be empty".to_string()));
        }

        let req_scope = req
            .apo_agent_id
            .clone()
            .or_else(|| req.session_id.clone())
            .unwrap_or_else(|| "anon".to_string());
        let req_hash = req.client_req_id.as_ref().map(|_| hash_ask_request(&req));

        // 1. Scoped idempotency check with request hash verification
        if let Some(ref req_id) = req.client_req_id {
            if let Some(existing) = self.db.get_decision_by_scoped_req_id(&req_scope, req_id)? {
                if existing.client_req_hash != req_hash {
                    return Err(DgateError::Conflict(format!(
                        "client_req_id '{}' already used with a different request payload",
                        req_id
                    )));
                }
                return Ok(decision_to_ask_response(&existing));
            }
        }

        // 2. Deterministic risk tiering + apo taint check
        let session_tainted = match (&self.apo, &req.apo_agent_id) {
            (Some(apo), Some(agent_id)) => apo.is_agent_tainted(agent_id),
            (Some(_), None) => true, // Unknown agent on configured APO is treated as tainted
            (None, _) => false,
        };
        let risk = classify_risk(
            &RiskInputs {
                reversible: req.reversible,
                blast_radius: req.blast_radius.clone(),
                external_visibility: req.external_visibility,
                requested_tier: req.requested_tier,
                consecutive_failures: req.consecutive_failures,
                session_tainted,
                project_key: req.project_key.clone(),
            },
            &self.config.policy,
        );

        let actor = req
            .apo_agent_id
            .as_deref()
            .map(|a| format!("agent:{}", a))
            .unwrap_or_else(|| "agent:unknown".to_string());

        // Tier 0: proceed immediately, zero interruptions, zero LLM calls
        if risk.tier == 0 {
            let new_dec = NewDecision {
                id: new_id("dec"),
                client_req_scope: req.client_req_id.as_ref().map(|_| req_scope.clone()),
                client_req_id: req.client_req_id,
                client_req_hash: req_hash,
                project_key: req.project_key,
                bloom_issue_key: req.bloom_issue_key,
                apo_agent_id: req.apo_agent_id,
                apo_thread_id: req.apo_thread_id,
                session_id: req.session_id,
                tainted: session_tainted,
                risk_tier: 0,
                escalation_reason: risk.escalation_reason,
                state: "auto_resolved".to_string(),
                question: req.question,
                context_summary: req.context_summary,
                options: req.options,
                recommended_option: req.recommended_option.clone(),
                lookup_meta: serde_json::json!({ "degraded_sources": [] }),
                resolution_source: Some("tier0_auto".to_string()),
                resolution_choice: req.recommended_option,
                resolution_text: Some("Tier 0 reversible local action: auto-proceed.".to_string()),
                resolution_refs: vec![],
            };
            let (dec, _) = self.db.insert_decision(&new_dec, &actor, &[])?;
            return Ok(decision_to_ask_response(&dec));
        }

        // 3. Parallel grounded retrieval (Taste Store + bloom settled decisions + second-brain)
        let (evidence, degraded_sources) = self.gather_evidence(&req, risk.tier).await?;

        // 4. Citation-gated semantic match (never auto-resolve tainted Tier-2 asks)
        let allow_auto_resolve = !(risk.tier >= 2 && session_tainted);
        if allow_auto_resolve && !evidence.is_empty() {
            let match_req = MatchRequest {
                question: req.question.clone(),
                context_summary: req.context_summary.clone(),
                options: req.options.clone(),
                evidence: evidence.clone(),
            };
            if let Ok(m) = self.llm.match_decision(&match_req).await {
                if let Some((source_label, refs)) =
                    validate_grounded_match(risk.tier, &req.options, &evidence, &m)
                {
                    let new_dec = NewDecision {
                        id: new_id("dec"),
                        client_req_scope: req.client_req_id.as_ref().map(|_| req_scope.clone()),
                        client_req_id: req.client_req_id,
                        client_req_hash: req_hash,
                        project_key: req.project_key,
                        bloom_issue_key: req.bloom_issue_key,
                        apo_agent_id: req.apo_agent_id,
                        apo_thread_id: req.apo_thread_id,
                        session_id: req.session_id,
                        tainted: session_tainted,
                        risk_tier: risk.tier,
                        escalation_reason: risk.escalation_reason,
                        state: "auto_resolved".to_string(),
                        question: req.question,
                        context_summary: req.context_summary,
                        options: req.options,
                        recommended_option: req.recommended_option,
                        lookup_meta: serde_json::json!({
                            "degraded_sources": degraded_sources,
                            "evidence_checked": evidence.len(),
                        }),
                        resolution_source: Some(source_label),
                        resolution_choice: m.choice,
                        resolution_text: m.answer_text.or(m.verbatim_excerpt),
                        resolution_refs: refs,
                    };
                    let (dec, _) = self.db.insert_decision(&new_dec, &actor, &[])?;
                    return Ok(decision_to_ask_response(&dec));
                }
            }
        }

        // 5. Escalation or Tier-1 checkpoint
        let decision_id = new_id("dec");
        let notify_tg_t1 = self
            .config
            .telegram
            .as_ref()
            .is_some_and(|t| t.notify_tier1);
        let (state, outbox_entries) = if risk.tier == 1 {
            let mut outbox = Vec::new();
            if notify_tg_t1 {
                outbox.push((
                    format!("dec:{}:telegram_notify", decision_id),
                    "telegram".to_string(),
                    "notify_decision".to_string(),
                    serde_json::json!({ "decision_id": decision_id }),
                ));
            }
            ("checkpoint_open".to_string(), outbox)
        } else {
            let mut outbox = Vec::new();
            if let Some(ref issue_key) = req.bloom_issue_key {
                outbox.push((
                    format!("dec:{}:bloom_tag", decision_id),
                    "bloom".to_string(),
                    "tag_issue".to_string(),
                    serde_json::json!({
                        "decision_id": decision_id,
                        "issue_key": issue_key,
                        "person": self.config.server.operator_handle,
                        "role": "decision",
                        "note": format!("[dgate {}] {}", decision_id, req.question),
                    }),
                ));
            }
            if self.config.telegram.is_some() {
                outbox.push((
                    format!("dec:{}:telegram_notify", decision_id),
                    "telegram".to_string(),
                    "notify_decision".to_string(),
                    serde_json::json!({ "decision_id": decision_id }),
                ));
            }
            ("pending_human".to_string(), outbox)
        };

        let new_dec = NewDecision {
            id: decision_id,
            client_req_scope: req.client_req_id.as_ref().map(|_| req_scope),
            client_req_id: req.client_req_id,
            client_req_hash: req_hash,
            project_key: req.project_key,
            bloom_issue_key: req.bloom_issue_key,
            apo_agent_id: req.apo_agent_id,
            apo_thread_id: req.apo_thread_id,
            session_id: req.session_id,
            tainted: session_tainted,
            risk_tier: risk.tier,
            escalation_reason: risk.escalation_reason,
            state,
            question: req.question,
            context_summary: req.context_summary,
            options: req.options,
            recommended_option: req.recommended_option,
            lookup_meta: serde_json::json!({
                "degraded_sources": degraded_sources,
                "evidence_checked": evidence.len(),
            }),
            resolution_source: None,
            resolution_choice: None,
            resolution_text: None,
            resolution_refs: vec![],
        };

        let (dec, _) = self.db.insert_decision(&new_dec, &actor, &outbox_entries)?;
        Ok(decision_to_ask_response(&dec))
    }

    /// Long-poll wait for a pending decision to leave `pending_human` (useful before `apo` is deployed).
    pub async fn wait_decision(
        &self,
        decision_id: &str,
        timeout_secs: u64,
    ) -> Result<AskDecisionResponse, DgateError> {
        let mut rx = self.db.subscribe();
        let current = self
            .db
            .get_decision(decision_id)?
            .ok_or_else(|| DgateError::NotFound(format!("decision {} not found", decision_id)))?;
        if current.state != "pending_human" {
            return Ok(decision_to_ask_response(&current));
        }

        let capped = Duration::from_secs(timeout_secs.clamp(1, 300));
        let deadline = tokio::time::Instant::now() + capped;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) if ev.entity_id == decision_id => {
                    if let Some(updated) = self.db.get_decision(decision_id)? {
                        if updated.state != "pending_human" {
                            return Ok(decision_to_ask_response(&updated));
                        }
                    }
                }
                Ok(Ok(_)) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                    if let Some(updated) = self.db.get_decision(decision_id)? {
                        if updated.state != "pending_human" {
                            return Ok(decision_to_ask_response(&updated));
                        }
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_) => break,
            }
        }

        let latest = self
            .db
            .get_decision(decision_id)?
            .ok_or_else(|| DgateError::NotFound(format!("decision {} not found", decision_id)))?;
        Ok(decision_to_ask_response(&latest))
    }

    async fn gather_evidence(
        &self,
        req: &AskDecisionRequest,
        risk_tier: u8,
    ) -> Result<(Vec<EvidenceItem>, Vec<String>), DgateError> {
        let mut evidence = Vec::new();
        let mut degraded = Vec::new();

        // Local Taste & Rule Store (live rules only)
        let all_rules = self.db.list_taste_rules(false)?;
        let action_seq = self.db.action_seq()?;
        let effective = resolve_effective_rules(
            &all_rules,
            req.project_key.as_deref(),
            req.session_id.as_deref(),
            action_seq,
            now_ms(),
            &self.config.taste.decay,
            true,
        );
        for r in effective {
            if risk_tier >= 2 && r.rule.strength != Some(PreferenceStrength::Must) {
                continue;
            }
            evidence.push(EvidenceItem {
                id: format!("rule:{}", r.rule.id),
                source_kind: "taste_rule".to_string(),
                is_must: r.rule.strength == Some(PreferenceStrength::Must),
                text: format!(
                    "[{} | {} | {}] {} (quotes: {})",
                    r.rule.dim_key,
                    r.rule.scope.as_str(),
                    r.rule.polarity.as_str(),
                    r.rule.rule_summary,
                    r.rule.quotes.join(" | ")
                ),
            });
        }

        let deadline = Duration::from_millis(self.config.policy.lookup_deadline_ms);

        let bloom_fut = async {
            match (&self.bloom, &req.bloom_issue_key) {
                (Some(client), Some(issue_key)) => {
                    match tokio::time::timeout(deadline, client.get_issue_brief(issue_key)).await {
                        Ok(Ok(val)) => Some(Ok((issue_key.clone(), val))),
                        _ => Some(Err("bloom")),
                    }
                }
                _ => None,
            }
        };

        // Only query second-brain for Tier 1 (or when Tier 2 explicitly wants background context;
        // Tier 2 can never auto-resolve from second-brain alone, so skipping SB on Tier 2 also
        // keeps private notes from unnecessarily leaving the tailnet).
        let sb_fut = async {
            if risk_tier >= 2 {
                return None;
            }
            match &self.second_brain {
                Some(client) => {
                    match tokio::time::timeout(deadline, client.search_chunks(&req.question, 5)).await
                    {
                        Ok(Ok(chunks)) => Some(Ok(chunks)),
                        _ => Some(Err("second_brain")),
                    }
                }
                None => None,
            }
        };

        let (bloom_res, sb_res) = tokio::join!(bloom_fut, sb_fut);

        if let Some(res) = bloom_res {
            match res {
                Ok((issue_key, val)) => {
                    let raw_brief = match val {
                        serde_json::Value::String(s) => s,
                        other => serde_json::to_string(&other).unwrap_or_default(),
                    };
                    // Only the explicit `## Settled Decisions` section of a bloom brief is authoritative;
                    // agent-authored Description, Checklist, and Handoff text is excluded.
                    if let Some(settled) = extract_settled_decisions_section(&raw_brief) {
                        evidence.push(EvidenceItem {
                            id: format!("bloom:{}", issue_key),
                            source_kind: "bloom_decision".to_string(),
                            is_must: true,
                            text: settled,
                        });
                    }
                }
                Err(src) => degraded.push(src.to_string()),
            }
        }

        if let Some(res) = sb_res {
            match res {
                Ok(chunks) => {
                    for ch in chunks {
                        evidence.push(EvidenceItem {
                            id: format!("sb:{}", ch.id),
                            source_kind: "second_brain".to_string(),
                            is_must: false,
                            text: format!("[{}] {}", ch.note_path, ch.text),
                        });
                    }
                }
                Err(src) => degraded.push(src.to_string()),
            }
        }

        Ok((evidence, degraded))
    }

    /// Resolve a `pending_human` decision (or override a `checkpoint_open` card),
    /// enqueue `apo` wakeup and `bloom` untag/note, and extract quote-grounded Ghost Proposals
    /// strictly from freeform authenticated operator text (never from agent option labels).
    pub async fn resolve_or_override(
        &self,
        decision_id: &str,
        expected_version: i64,
        is_override: bool,
        choice: Option<String>,
        reply_text: String,
        skip_apo_delivery: bool,
    ) -> Result<ResolveDecisionResponse, DgateError> {
        let trimmed_reply = reply_text.trim().to_string();
        let trimmed_choice = choice
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if trimmed_reply.is_empty() && trimmed_choice.is_none() {
            return Err(DgateError::BadRequest(
                "either choice or reply_text is required".to_string(),
            ));
        }

        let current = self
            .db
            .get_decision(decision_id)?
            .ok_or_else(|| DgateError::NotFound(format!("decision {} not found", decision_id)))?;

        let (expected_state, next_state) = if is_override {
            ("checkpoint_open", "overridden")
        } else {
            ("pending_human", "resolved")
        };

        let display_answer = if !trimmed_reply.is_empty() {
            trimmed_reply.clone()
        } else {
            trimmed_choice.clone().unwrap_or_default()
        };

        let mut outbox = Vec::new();
        if !skip_apo_delivery {
            if let Some(ref agent_id) = current.apo_agent_id {
                outbox.push((
                    format!("dec:{}:apo_deliver:v{}", decision_id, expected_version + 1),
                    "apo".to_string(),
                    "deliver_resolution".to_string(),
                    serde_json::json!({
                        "decision_id": decision_id,
                        "to_agent_id": agent_id,
                        "thread_id": current.apo_thread_id,
                        "state": next_state,
                        "choice": trimmed_choice,
                        "reply_text": display_answer,
                    }),
                ));
            }
        }
        // Always enqueue untag by decision_id when bloom_issue_key exists so even a resolution
        // racing ahead of `tag_issue` looks up `bloom_tag_id` cleanly at outbox dispatch time.
        if let Some(ref issue_key) = current.bloom_issue_key {
            outbox.push((
                format!("dec:{}:bloom_untag", decision_id),
                "bloom".to_string(),
                "untag_issue".to_string(),
                serde_json::json!({ "decision_id": decision_id }),
            ));
            outbox.push((
                format!("dec:{}:bloom_note:v{}", decision_id, expected_version + 1),
                "bloom".to_string(),
                "add_note".to_string(),
                serde_json::json!({
                    "issue_key": issue_key,
                    "kind": "comment",
                    "body": format!(
                        "Decision {} ({}): {}\nAnswer: {}",
                        decision_id, next_state, current.question, display_answer
                    ),
                }),
            ));
        }

        if self.config.telegram.is_some() {
            outbox.push((
                format!("dec:{}:telegram_resolved:v{}", decision_id, expected_version + 1),
                "telegram".to_string(),
                "mark_resolved".to_string(),
                serde_json::json!({ "decision_id": decision_id }),
            ));
        }

        let updated = self.db.resolve_decision_cas(
            decision_id,
            expected_version,
            expected_state,
            next_state,
            "human",
            trimmed_choice.as_deref(),
            &display_answer,
            "human",
            &outbox,
        )?;

        // Run extraction only when the operator typed freeform text (not a pure option tap).
        let mut proposals = Vec::new();
        if !trimmed_reply.is_empty() {
            if let Ok(raw_items) = self
                .llm
                .extract_preferences(&trimmed_reply, updated.project_key.as_deref())
                .await
            {
                if let Ok(created) = queue_proposals_from_operator_reply(
                    &self.db,
                    &updated,
                    &trimmed_reply,
                    &raw_items,
                ) {
                    if self.config.telegram.is_some() {
                        for prop in &created {
                            let _ = self.db.enqueue_outbox(
                                &format!("prop:{}:telegram_notify", prop.id),
                                "telegram",
                                "notify_proposal",
                                &serde_json::json!({ "proposal_id": prop.id }),
                            );
                        }
                    }
                    proposals = created;
                }
            }
        }

        Ok(ResolveDecisionResponse {
            decision: updated,
            proposals,
        })
    }

    pub async fn approve_ghost_proposal(
        &self,
        proposal_id: &str,
        overrides: &ApproveProposalOverrides,
    ) -> Result<RuleProposal, DgateError> {
        let prop = approve_proposal(
            &self.db,
            proposal_id,
            overrides,
            &self.config.taste.decay,
            self.config.skills.as_ref(),
        )
        .await?;
        if self.config.telegram.is_some() {
            let _ = self.db.enqueue_outbox(
                &format!("prop:{}:telegram_done", prop.id),
                "telegram",
                "mark_proposal_done",
                &serde_json::json!({ "proposal_id": prop.id }),
            );
        }
        Ok(prop)
    }

    pub fn dismiss_ghost_proposal(&self, proposal_id: &str) -> Result<RuleProposal, DgateError> {
        let prop = self
            .db
            .update_proposal_status(proposal_id, "pending", "dismissed", None, &[])?;
        if self.config.telegram.is_some() {
            let _ = self.db.enqueue_outbox(
                &format!("prop:{}:telegram_done", prop.id),
                "telegram",
                "mark_proposal_done",
                &serde_json::json!({ "proposal_id": prop.id }),
            );
        }
        Ok(prop)
    }
}

/// Deterministic citation & quote validator for LLM matcher responses.
/// Enforces:
/// 1. Excerpt has at least 8 non-whitespace chars.
/// 2. Every cited ID exists in `evidence`.
/// 3. If options were provided, `choice` must match a declared option ID.
/// 4. The SAME cited item that verifies `verbatim_excerpt` must itself be authoritative
///    (`bloom_decision` or `is_must == true`) for Tier 2.
pub fn validate_grounded_match(
    risk_tier: u8,
    options: &[DecisionOption],
    evidence: &[EvidenceItem],
    resp: &crate::llm::MatchResponse,
) -> Option<(String, Vec<String>)> {
    if !resp.matched || resp.citation_ids.is_empty() {
        return None;
    }
    let excerpt = resp.verbatim_excerpt.as_deref()?.trim();
    if excerpt.chars().filter(|c| !c.is_whitespace()).count() < 8 {
        return None;
    }

    if !options.is_empty() {
        let chosen = resp.choice.as_deref()?.trim();
        if !options.iter().any(|o| o.id == chosen) {
            return None;
        }
    }

    let by_id: HashMap<&str, &EvidenceItem> = evidence.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut cited_items = Vec::new();
    for cid in &resp.citation_ids {
        let item = by_id.get(cid.as_str())?;
        cited_items.push(*item);
    }

    let matching_item = cited_items.iter().copied().find(|item| {
        let quote_ok = verify_quote(&item.text, excerpt);
        if !quote_ok {
            return false;
        }
        if risk_tier >= 2 {
            item.source_kind == "bloom_decision" || item.is_must
        } else {
            true
        }
    })?;

    Some((matching_item.source_kind.clone(), resp.citation_ids.clone()))
}

fn decision_to_ask_response(dec: &Decision) -> AskDecisionResponse {
    let action = match dec.state.as_str() {
        "auto_resolved" | "resolved" => "proceed",
        "checkpoint_open" => "proceed_with_checkpoint",
        "overridden" => "override",
        "canceled" => "canceled",
        _ => "wait",
    }
    .to_string();

    let resolution = if dec.resolution_source.is_some()
        || dec.resolution_choice.is_some()
        || dec.resolution_text.is_some()
    {
        Some(ResolutionSummary {
            choice: dec.resolution_choice.clone(),
            text: dec.resolution_text.clone(),
            source: dec.resolution_source.clone(),
            refs: dec.resolution_refs.clone(),
        })
    } else {
        None
    };

    let degraded_sources = dec
        .lookup_meta
        .get("degraded_sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    AskDecisionResponse {
        decision_id: dec.id.clone(),
        risk_tier: dec.risk_tier,
        escalation_reason: dec.escalation_reason.clone(),
        state: dec.state.clone(),
        action,
        resolution,
        degraded_sources,
    }
}
