pub mod migrations;
pub mod models;

use crate::config::{ensure_private_dir, TasteDecayConfig};
use crate::db::models::*;
use crate::taste::{upsert_taste_rule_in_tx, TasteUpsertInput};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn new_id(prefix: &str) -> String {
    format!("{}_{}", prefix, ulid::Ulid::new())
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    events_tx: broadcast::Sender<StreamEvent>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, DgateError> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)
                .map_err(|e| DgateError::Internal(format!("create db dir: {}", e)))?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        migrations::apply_migrations(&conn)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let (events_tx, _) = broadcast::channel(512);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            events_tx,
        })
    }

    pub fn open_in_memory() -> Result<Self, DgateError> {
        let conn = Connection::open_in_memory()?;
        migrations::apply_migrations(&conn)?;
        let (events_tx, _) = broadcast::channel(512);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            events_tx,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamEvent> {
        self.events_tx.subscribe()
    }

    fn emit_after_commit(&self, events: Vec<StreamEvent>) {
        for ev in events {
            let _ = self.events_tx.send(ev);
        }
    }

    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("sqlite mutex poisoned")
    }

    pub fn current_event_seq(&self) -> Result<i64, DgateError> {
        let conn = self.lock_conn();
        let seq: Option<i64> = conn
            .query_row("SELECT MAX(seq) FROM decision_events", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(seq.unwrap_or(0))
    }

    pub fn events_since(&self, after_seq: i64, limit: i64) -> Result<Vec<StreamEvent>, DgateError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, event_type, entity_id, actor, payload_json, created_at
             FROM decision_events WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_seq, limit], |r| {
            let payload_str: String = r.get(4)?;
            let payload = serde_json::from_str(&payload_str).unwrap_or(serde_json::Value::Null);
            Ok(StreamEvent {
                seq: r.get(0)?,
                event_type: r.get(1)?,
                entity_id: r.get(2)?,
                actor: r.get(3)?,
                payload,
                created_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn action_seq(&self) -> Result<i64, DgateError> {
        let conn = self.lock_conn();
        read_action_seq(&conn)
    }

    pub fn get_decision_by_scoped_req_id(
        &self,
        scope: &str,
        client_req_id: &str,
    ) -> Result<Option<Decision>, DgateError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM decisions WHERE client_req_scope = ?1 AND client_req_id = ?2",
            DECISION_COLS
        ))?;
        stmt.query_row(params![scope, client_req_id], row_to_decision)
            .optional()
            .map_err(DgateError::from)
    }

    pub fn get_decision(&self, id: &str) -> Result<Option<Decision>, DgateError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM decisions WHERE id = ?1",
            DECISION_COLS
        ))?;
        stmt.query_row(params![id], row_to_decision)
            .optional()
            .map_err(DgateError::from)
    }

    /// Lists decisions ordered by highest risk tier first, then oldest-first within a tier
    /// so new arrivals never shift existing mobile triage buttons under the operator's thumb.
    pub fn list_decisions(
        &self,
        states: Option<&[&str]>,
        project_key: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Decision>, DgateError> {
        let conn = self.lock_conn();
        let mut sql = format!("SELECT {} FROM decisions WHERE 1=1", DECISION_COLS);
        let mut dyn_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(st) = states {
            if !st.is_empty() {
                let placeholders: Vec<String> = st
                    .iter()
                    .enumerate()
                    .map(|(i, _)| format!("?{}", dyn_params.len() + i + 1))
                    .collect();
                sql.push_str(&format!(" AND state IN ({})", placeholders.join(",")));
                for s in st {
                    dyn_params.push(rusqlite::types::Value::Text((*s).to_string()));
                }
            }
        }
        if let Some(proj) = project_key {
            dyn_params.push(rusqlite::types::Value::Text(proj.to_string()));
            sql.push_str(&format!(" AND project_key = ?{}", dyn_params.len()));
        }
        dyn_params.push(rusqlite::types::Value::Integer(limit));
        sql.push_str(&format!(
            " ORDER BY risk_tier DESC, created_at ASC LIMIT ?{}",
            dyn_params.len()
        ));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params.iter()), row_to_decision)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Insert a new decision atomically along with optional outbox side effects.
    /// If `(client_req_scope, client_req_id)` already exists:
    /// - returns existing decision idempotently when `client_req_hash` matches;
    /// - returns `Conflict` when `client_req_hash` differs (prevents replaying an old `proceed`).
    pub fn insert_decision(
        &self,
        new_dec: &NewDecision,
        actor: &str,
        outbox_entries: &[(String, String, String, serde_json::Value)],
    ) -> Result<(Decision, bool), DgateError> {
        let mut emitted = Vec::new();
        let result = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

            if let (Some(ref scope), Some(ref req_id)) =
                (&new_dec.client_req_scope, &new_dec.client_req_id)
            {
                let existing: Option<Decision> = tx
                    .query_row(
                        &format!(
                            "SELECT {} FROM decisions WHERE client_req_scope = ?1 AND client_req_id = ?2",
                            DECISION_COLS
                        ),
                        params![scope, req_id],
                        row_to_decision,
                    )
                    .optional()?;
                if let Some(dec) = existing {
                    if dec.client_req_hash != new_dec.client_req_hash {
                        return Err(DgateError::Conflict(format!(
                            "client_req_id '{}' already used with a different request payload",
                            req_id
                        )));
                    }
                    tx.commit()?;
                    return Ok((dec, false));
                }
            }

            let now = now_rfc3339();
            let resolved_at = if new_dec.state == "auto_resolved" {
                Some(now.clone())
            } else {
                None
            };
            let options_json = serde_json::to_string(&new_dec.options)?;
            let lookup_meta_json = serde_json::to_string(&new_dec.lookup_meta)?;
            let refs_json = serde_json::to_string(&new_dec.resolution_refs)?;

            tx.execute(
                "INSERT INTO decisions (
                    id, client_req_scope, client_req_id, client_req_hash,
                    project_key, bloom_issue_key, apo_agent_id, apo_thread_id,
                    session_id, tainted, risk_tier, escalation_reason, state, version,
                    question, context_summary, options_json, recommended_option, lookup_meta_json,
                    resolution_source, resolution_choice, resolution_text, resolution_refs_json,
                    created_at, updated_at, resolved_at
                ) VALUES (
                    ?1, ?2, ?3, ?4,
                    ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12, ?13, 1,
                    ?14, ?15, ?16, ?17, ?18,
                    ?19, ?20, ?21, ?22,
                    ?23, ?23, ?24
                )",
                params![
                    new_dec.id,
                    new_dec.client_req_scope,
                    new_dec.client_req_id,
                    new_dec.client_req_hash,
                    new_dec.project_key,
                    new_dec.bloom_issue_key,
                    new_dec.apo_agent_id,
                    new_dec.apo_thread_id,
                    new_dec.session_id,
                    if new_dec.tainted { 1 } else { 0 },
                    new_dec.risk_tier as i64,
                    new_dec.escalation_reason,
                    new_dec.state,
                    new_dec.question,
                    new_dec.context_summary,
                    options_json,
                    new_dec.recommended_option,
                    lookup_meta_json,
                    new_dec.resolution_source,
                    new_dec.resolution_choice,
                    new_dec.resolution_text,
                    refs_json,
                    now,
                    resolved_at,
                ],
            )?;

            for (dedup_key, target_system, action, payload) in outbox_entries {
                enqueue_outbox_in_tx(&tx, dedup_key, target_system, action, payload, &now)?;
            }

            let ev = record_event_in_tx(
                &tx,
                "decision_created",
                &new_dec.id,
                actor,
                serde_json::json!({
                    "state": new_dec.state,
                    "risk_tier": new_dec.risk_tier,
                    "project_key": new_dec.project_key,
                    "bloom_issue_key": new_dec.bloom_issue_key,
                }),
                &now,
            )?;
            emitted.push(ev);

            let dec = tx.query_row(
                &format!("SELECT {} FROM decisions WHERE id = ?1", DECISION_COLS),
                params![new_dec.id],
                row_to_decision,
            )?;
            tx.commit()?;
            dec
        };

        self.emit_after_commit(emitted);
        Ok((result, true))
    }

    pub fn set_decision_bloom_tag(&self, decision_id: &str, tag_id: &str) -> Result<(), DgateError> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE decisions SET bloom_tag_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![tag_id, now_rfc3339(), decision_id],
        )?;
        Ok(())
    }

    /// CAS resolution of a `pending_human` decision (or override of `checkpoint_open`).
    pub fn resolve_decision_cas(
        &self,
        id: &str,
        expected_version: i64,
        expected_state: &str,
        next_state: &str,
        resolution_source: &str,
        choice: Option<&str>,
        reply_text: &str,
        actor: &str,
        outbox_entries: &[(String, String, String, serde_json::Value)],
    ) -> Result<Decision, DgateError> {
        let mut emitted = Vec::new();
        let dec = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = now_rfc3339();

            let changed = tx.execute(
                "UPDATE decisions
                 SET state = ?1,
                     version = version + 1,
                     resolution_source = ?2,
                     resolution_choice = ?3,
                     resolution_text = ?4,
                     updated_at = ?5,
                     resolved_at = ?5
                 WHERE id = ?6 AND version = ?7 AND state = ?8",
                params![
                    next_state,
                    resolution_source,
                    choice,
                    reply_text,
                    now,
                    id,
                    expected_version,
                    expected_state,
                ],
            )?;

            if changed == 0 {
                let exists: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT state, version FROM decisions WHERE id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                return match exists {
                    None => Err(DgateError::NotFound(format!("decision {} not found", id))),
                    Some((st, ver)) => Err(DgateError::Conflict(format!(
                        "decision {} CAS mismatch (current state={}, version={})",
                        id, st, ver
                    ))),
                };
            }

            bump_action_seq_in_tx(&tx)?;

            for (dedup_key, target_system, action, payload) in outbox_entries {
                enqueue_outbox_in_tx(&tx, dedup_key, target_system, action, payload, &now)?;
            }

            let ev = record_event_in_tx(
                &tx,
                "decision_resolved",
                id,
                actor,
                serde_json::json!({
                    "state": next_state,
                    "choice": choice,
                    "source": resolution_source,
                }),
                &now,
            )?;
            emitted.push(ev);

            let updated = tx.query_row(
                &format!("SELECT {} FROM decisions WHERE id = ?1", DECISION_COLS),
                params![id],
                row_to_decision,
            )?;
            tx.commit()?;
            updated
        };

        self.emit_after_commit(emitted);
        Ok(dec)
    }

    pub fn upsert_taste_rule(
        &self,
        input: &TasteUpsertInput,
        decay: &TasteDecayConfig,
        actor: &str,
    ) -> Result<TasteRule, DgateError> {
        let mut emitted = Vec::new();
        let rule = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now_iso = now_rfc3339();
            let ts_ms = now_ms();
            let action_seq = bump_action_seq_in_tx(&tx)?;
            let rule = upsert_taste_rule_in_tx(&tx, input, decay, action_seq, &now_iso, ts_ms)?;
            let ev = record_event_in_tx(
                &tx,
                "taste_updated",
                &rule.id,
                actor,
                serde_json::json!({
                    "dim_key": rule.dim_key,
                    "scope": rule.scope.as_str(),
                    "status": rule.status.as_str(),
                    "revision": rule.revision,
                }),
                &now_iso,
            )?;
            emitted.push(ev);
            tx.commit()?;
            rule
        };
        self.emit_after_commit(emitted);
        Ok(rule)
    }

    /// Atomically verifies `proposal.status == 'pending'`, upserts the live taste rule,
    /// and marks the proposal `approved` in one `BEGIN IMMEDIATE` transaction.
    pub fn approve_taste_proposal_atomic(
        &self,
        proposal_id: &str,
        input: &TasteUpsertInput,
        decay: &TasteDecayConfig,
        actor: &str,
    ) -> Result<RuleProposal, DgateError> {
        let mut emitted = Vec::new();
        let updated = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now_iso = now_rfc3339();
            let ts_ms = now_ms();

            let curr_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM rule_proposals WHERE id = ?1",
                    params![proposal_id],
                    |r| r.get(0),
                )
                .optional()?;
            match curr_status.as_deref() {
                None => {
                    return Err(DgateError::NotFound(format!(
                        "proposal {} not found",
                        proposal_id
                    )))
                }
                Some("pending") => {}
                Some(other) => {
                    return Err(DgateError::Conflict(format!(
                        "proposal {} is already {}",
                        proposal_id, other
                    )))
                }
            }

            let action_seq = bump_action_seq_in_tx(&tx)?;
            let rule = upsert_taste_rule_in_tx(&tx, input, decay, action_seq, &now_iso, ts_ms)?;

            tx.execute(
                "UPDATE rule_proposals
                 SET status = 'approved', applied_ref = ?1, updated_at = ?2
                 WHERE id = ?3 AND status = 'pending'",
                params![rule.id, now_iso, proposal_id],
            )?;

            emitted.push(record_event_in_tx(
                &tx,
                "taste_updated",
                &rule.id,
                actor,
                serde_json::json!({
                    "dim_key": rule.dim_key,
                    "scope": rule.scope.as_str(),
                    "status": rule.status.as_str(),
                    "revision": rule.revision,
                }),
                &now_iso,
            )?);
            emitted.push(record_event_in_tx(
                &tx,
                "proposal_updated",
                proposal_id,
                actor,
                serde_json::json!({ "status": "approved", "applied_ref": rule.id }),
                &now_iso,
            )?);

            let row = tx.query_row(
                &format!("SELECT {} FROM rule_proposals WHERE id = ?1", PROPOSAL_COLS),
                params![proposal_id],
                row_to_proposal,
            )?;
            tx.commit()?;
            row
        };
        self.emit_after_commit(emitted);
        Ok(updated)
    }

    pub fn list_taste_rules(&self, include_retired: bool) -> Result<Vec<TasteRule>, DgateError> {
        let conn = self.lock_conn();
        let sql = if include_retired {
            format!("SELECT {} FROM taste_rules ORDER BY updated_at_ms DESC", TASTE_COLS)
        } else {
            format!(
                "SELECT {} FROM taste_rules WHERE status != 'retired' ORDER BY updated_at_ms DESC",
                TASTE_COLS
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_taste_rule)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_taste_rule(&self, id: &str) -> Result<Option<TasteRule>, DgateError> {
        let conn = self.lock_conn();
        conn.query_row(
            &format!("SELECT {} FROM taste_rules WHERE id = ?1", TASTE_COLS),
            params![id],
            row_to_taste_rule,
        )
        .optional()
        .map_err(DgateError::from)
    }

    pub fn restore_taste_rule(&self, id: &str, actor: &str) -> Result<Option<TasteRule>, DgateError> {
        let mut emitted = Vec::new();
        let restored = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let existing: TasteRule = tx
                .query_row(
                    &format!("SELECT {} FROM taste_rules WHERE id = ?1", TASTE_COLS),
                    params![id],
                    row_to_taste_rule,
                )
                .optional()?
                .ok_or_else(|| DgateError::NotFound(format!("taste rule {} not found", id)))?;

            let now_iso = now_rfc3339();
            let ts_ms = now_ms();
            let action_seq = bump_action_seq_in_tx(&tx)?;

            let out = if existing.superseded_history.is_empty() {
                if existing.polarity == PreferencePolarity::Indifferent
                    || existing.status == DimensionStatus::Superseded
                {
                    tx.execute("DELETE FROM taste_rules WHERE id = ?1", params![id])?;
                    None
                } else {
                    return Err(DgateError::Conflict(format!(
                        "taste rule {} has no superseded history to restore",
                        id
                    )));
                }
            } else {
                let mut hist = existing.superseded_history.clone();
                let prev = hist.remove(0);
                let quotes = prev.quote.into_iter().collect::<Vec<_>>();
                let summary = prev.rule_summary.unwrap_or_else(|| existing.rule_summary.clone());
                let next_rev = existing.revision + 1;
                tx.execute(
                    "UPDATE taste_rules
                     SET label = ?1, status = ?2, weight = ?3, polarity = ?4, strength = ?5,
                         rule_summary = ?6, revision = ?7, last_action_seq = ?8,
                         quotes_json = ?9, superseded_history_json = ?10,
                         updated_at = ?11, updated_at_ms = ?12
                     WHERE id = ?13",
                    params![
                        prev.label,
                        prev.status.as_str(),
                        prev.weight,
                        prev.polarity.unwrap_or(PreferencePolarity::Want).as_str(),
                        prev.strength.map(|s| s.as_str()),
                        summary,
                        next_rev,
                        action_seq,
                        serde_json::to_string(&quotes)?,
                        serde_json::to_string(&hist)?,
                        now_iso,
                        ts_ms,
                        id,
                    ],
                )?;
                let updated = tx.query_row(
                    &format!("SELECT {} FROM taste_rules WHERE id = ?1", TASTE_COLS),
                    params![id],
                    row_to_taste_rule,
                )?;
                Some(updated)
            };

            let ev = record_event_in_tx(
                &tx,
                "taste_updated",
                id,
                actor,
                serde_json::json!({ "action": "restore", "removed": out.is_none() }),
                &now_iso,
            )?;
            emitted.push(ev);
            tx.commit()?;
            out
        };

        self.emit_after_commit(emitted);
        Ok(restored)
    }

    pub fn insert_proposal(&self, p: &NewRuleProposal, actor: &str) -> Result<RuleProposal, DgateError> {
        let mut emitted = Vec::new();
        let created = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = now_rfc3339();
            tx.execute(
                "INSERT INTO rule_proposals (
                    id, source_decision_id, target_kind, scope, context_id,
                    dim_key, label, proposed_rule, target_path, source_quote,
                    payload_json, status, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'pending', ?12, ?12)",
                params![
                    p.id,
                    p.source_decision_id,
                    p.target_kind,
                    p.scope.as_str(),
                    p.context_id,
                    p.dim_key,
                    p.label,
                    p.proposed_rule,
                    p.target_path,
                    p.source_quote,
                    serde_json::to_string(&p.payload)?,
                    now,
                ],
            )?;
            let ev = record_event_in_tx(
                &tx,
                "proposal_created",
                &p.id,
                actor,
                serde_json::json!({
                    "dim_key": p.dim_key,
                    "target_kind": p.target_kind,
                    "scope": p.scope.as_str(),
                }),
                &now,
            )?;
            emitted.push(ev);
            let row = tx.query_row(
                &format!("SELECT {} FROM rule_proposals WHERE id = ?1", PROPOSAL_COLS),
                params![p.id],
                row_to_proposal,
            )?;
            tx.commit()?;
            row
        };
        self.emit_after_commit(emitted);
        Ok(created)
    }

    pub fn get_proposal(&self, id: &str) -> Result<Option<RuleProposal>, DgateError> {
        let conn = self.lock_conn();
        conn.query_row(
            &format!("SELECT {} FROM rule_proposals WHERE id = ?1", PROPOSAL_COLS),
            params![id],
            row_to_proposal,
        )
        .optional()
        .map_err(DgateError::from)
    }

    pub fn list_proposals(&self, status: Option<&str>, limit: i64) -> Result<Vec<RuleProposal>, DgateError> {
        let conn = self.lock_conn();
        let mut out = Vec::new();
        if let Some(st) = status {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM rule_proposals WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2",
                PROPOSAL_COLS
            ))?;
            for r in stmt.query_map(params![st, limit], row_to_proposal)? {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM rule_proposals ORDER BY created_at DESC LIMIT ?1",
                PROPOSAL_COLS
            ))?;
            for r in stmt.query_map(params![limit], row_to_proposal)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn is_dim_recently_dismissed(
        &self,
        dim_key: &str,
        context_id: Option<&str>,
    ) -> Result<bool, DgateError> {
        let conn = self.lock_conn();
        let cutoff = (Utc::now() - chrono::Duration::days(14))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM rule_proposals
             WHERE dim_key = ?1
               AND COALESCE(context_id, '') = COALESCE(?2, '')
               AND status = 'dismissed'
               AND updated_at >= ?3",
            params![dim_key, context_id, cutoff],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn update_proposal_status(
        &self,
        id: &str,
        expected_status: &str,
        next_status: &str,
        applied_ref: Option<&str>,
        outbox_entries: &[(String, String, String, serde_json::Value)],
    ) -> Result<RuleProposal, DgateError> {
        let mut emitted = Vec::new();
        let updated = {
            let mut conn = self.lock_conn();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = now_rfc3339();
            let changed = tx.execute(
                "UPDATE rule_proposals
                 SET status = ?1, applied_ref = COALESCE(?2, applied_ref), updated_at = ?3
                 WHERE id = ?4 AND status = ?5",
                params![next_status, applied_ref, now, id, expected_status],
            )?;
            if changed == 0 {
                return Err(DgateError::Conflict(format!(
                    "proposal {} is not in state {}",
                    id, expected_status
                )));
            }
            for (dedup_key, target_system, action, payload) in outbox_entries {
                enqueue_outbox_in_tx(&tx, dedup_key, target_system, action, payload, &now)?;
            }
            emitted.push(record_event_in_tx(
                &tx,
                "proposal_updated",
                id,
                "human",
                serde_json::json!({ "status": next_status, "applied_ref": applied_ref }),
                &now,
            )?);
            let row = tx.query_row(
                &format!("SELECT {} FROM rule_proposals WHERE id = ?1", PROPOSAL_COLS),
                params![id],
                row_to_proposal,
            )?;
            tx.commit()?;
            row
        };
        self.emit_after_commit(emitted);
        Ok(updated)
    }

    pub fn enqueue_outbox(
        &self,
        dedup_key: &str,
        target_system: &str,
        action: &str,
        payload: &serde_json::Value,
    ) -> Result<(), DgateError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        enqueue_outbox_in_tx(&tx, dedup_key, target_system, action, payload, &now_rfc3339())?;
        tx.commit()?;
        Ok(())
    }

    pub fn claim_due_outbox(&self, limit: i64) -> Result<Vec<OutboxItem>, DgateError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_rfc3339();
        let mut stmt = tx.prepare(
            "SELECT id, dedup_key, target_system, action, payload_json, state, attempts,
                    next_attempt_at, last_error, created_at, updated_at
             FROM sync_outbox
             WHERE state = 'pending' AND next_attempt_at <= ?1
             ORDER BY id ASC LIMIT ?2",
        )?;
        let items: Vec<OutboxItem> = stmt
            .query_map(params![now, limit], |r| {
                let p_str: String = r.get(4)?;
                Ok(OutboxItem {
                    id: r.get(0)?,
                    dedup_key: r.get(1)?,
                    target_system: r.get(2)?,
                    action: r.get(3)?,
                    payload: serde_json::from_str(&p_str).unwrap_or(serde_json::Value::Null),
                    state: r.get(5)?,
                    attempts: r.get(6)?,
                    next_attempt_at: r.get(7)?,
                    last_error: r.get(8)?,
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        for item in &items {
            tx.execute(
                "UPDATE sync_outbox SET state = 'in_flight', attempts = attempts + 1, updated_at = ?1 WHERE id = ?2",
                params![now, item.id],
            )?;
        }
        tx.commit()?;
        Ok(items)
    }

    pub fn mark_outbox_done(&self, id: i64) -> Result<(), DgateError> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sync_outbox SET state = 'done', updated_at = ?1 WHERE id = ?2",
            params![now_rfc3339(), id],
        )?;
        Ok(())
    }

    pub fn mark_outbox_retry(
        &self,
        id: i64,
        attempts: i64,
        err_msg: &str,
        max_attempts: i64,
    ) -> Result<(), DgateError> {
        let conn = self.lock_conn();
        let now = Utc::now();
        let now_str = now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        if attempts >= max_attempts {
            conn.execute(
                "UPDATE sync_outbox SET state = 'dead_letter', last_error = ?1, updated_at = ?2 WHERE id = ?3",
                params![err_msg, now_str, id],
            )?;
        } else {
            let backoff_secs = (2_i64.saturating_pow(attempts.min(8) as u32)).min(300);
            let next_at = (now + chrono::Duration::seconds(backoff_secs))
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            conn.execute(
                "UPDATE sync_outbox SET state = 'pending', next_attempt_at = ?1, last_error = ?2, updated_at = ?3 WHERE id = ?4",
                params![next_at, err_msg, now_str, id],
            )?;
        }
        Ok(())
    }

    pub fn outbox_counts(&self) -> Result<(i64, i64), DgateError> {
        let conn = self.lock_conn();
        let pending: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sync_outbox WHERE state IN ('pending', 'in_flight')",
            [],
            |r| r.get(0),
        )?;
        let dlq: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sync_outbox WHERE state = 'dead_letter'",
            [],
            |r| r.get(0),
        )?;
        Ok((pending, dlq))
    }

    pub fn requeue_dead_letters(&self) -> Result<usize, DgateError> {
        let conn = self.lock_conn();
        let now = now_rfc3339();
        let n = conn.execute(
            "UPDATE sync_outbox SET state = 'pending', attempts = 0, next_attempt_at = ?1, updated_at = ?1 WHERE state = 'dead_letter'",
            params![now],
        )?;
        Ok(n)
    }

    pub fn recover_inflight_outbox(&self) -> Result<usize, DgateError> {
        let conn = self.lock_conn();
        let n = conn.execute(
            "UPDATE sync_outbox SET state = 'pending', updated_at = ?1 WHERE state = 'in_flight'",
            params![now_rfc3339()],
        )?;
        Ok(n)
    }

    pub fn get_meta_i64(&self, key: &str) -> Result<i64, DgateError> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row("SELECT value FROM meta_state WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?;
        Ok(raw.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0))
    }

    pub fn set_meta_i64(&self, key: &str, value: i64) -> Result<(), DgateError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO meta_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value.to_string()],
        )?;
        Ok(())
    }

    pub fn record_telegram_message(
        &self,
        entity_kind: &str,
        entity_id: &str,
        chat_id: i64,
        message_id: i64,
    ) -> Result<(), DgateError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO telegram_messages (entity_kind, entity_id, chat_id, message_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(entity_kind, entity_id)
             DO UPDATE SET chat_id = excluded.chat_id, message_id = excluded.message_id, created_at = excluded.created_at",
            params![entity_kind, entity_id, chat_id, message_id, now_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_telegram_message(
        &self,
        entity_kind: &str,
        entity_id: &str,
    ) -> Result<Option<(i64, i64)>, DgateError> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT chat_id, message_id FROM telegram_messages WHERE entity_kind = ?1 AND entity_id = ?2",
            params![entity_kind, entity_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(DgateError::from)
    }

    pub fn lookup_telegram_entity(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<(String, String)>, DgateError> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT entity_kind, entity_id FROM telegram_messages WHERE chat_id = ?1 AND message_id = ?2",
            params![chat_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(DgateError::from)
    }

    pub fn emit_external_event(&self, event_type: &str, entity_id: &str, actor: &str, payload: serde_json::Value) {
        let ev = {
            let mut conn = self.lock_conn();
            let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
                return;
            };
            let now = now_rfc3339();
            let Ok(ev) = record_event_in_tx(&tx, event_type, entity_id, actor, payload, &now) else {
                return;
            };
            if tx.commit().is_err() {
                return;
            }
            ev
        };
        self.emit_after_commit(vec![ev]);
    }
}

pub(crate) const DECISION_COLS: &str = "id, client_req_scope, client_req_id, client_req_hash,
    project_key, bloom_issue_key, bloom_tag_id,
    apo_agent_id, apo_thread_id, session_id, tainted, risk_tier, escalation_reason, state, version,
    question, context_summary, options_json, recommended_option, lookup_meta_json,
    resolution_source, resolution_choice, resolution_text, resolution_refs_json,
    created_at, updated_at, resolved_at";

pub(crate) const TASTE_COLS: &str = "id, dim_key, label, kind, origin, status, scope, context_id,
    polarity, strength, rule_summary, weight, evidence_count, revision, last_action_seq,
    quotes_json, superseded_history_json, source_decision_id, created_at, updated_at, updated_at_ms";

pub(crate) const PROPOSAL_COLS: &str = "id, source_decision_id, target_kind, scope, context_id,
    dim_key, label, proposed_rule, target_path, source_quote, payload_json, status, applied_ref,
    created_at, updated_at";

pub(crate) fn row_to_decision(r: &rusqlite::Row<'_>) -> rusqlite::Result<Decision> {
    let options_str: String = r.get(17)?;
    let lookup_str: String = r.get(19)?;
    let refs_str: String = r.get(23)?;
    Ok(Decision {
        id: r.get(0)?,
        client_req_scope: r.get(1)?,
        client_req_id: r.get(2)?,
        client_req_hash: r.get(3)?,
        project_key: r.get(4)?,
        bloom_issue_key: r.get(5)?,
        bloom_tag_id: r.get(6)?,
        apo_agent_id: r.get(7)?,
        apo_thread_id: r.get(8)?,
        session_id: r.get(9)?,
        tainted: r.get::<_, i64>(10)? != 0,
        risk_tier: r.get::<_, i64>(11)? as u8,
        escalation_reason: r.get(12)?,
        state: r.get(13)?,
        version: r.get(14)?,
        question: r.get(15)?,
        context_summary: r.get(16)?,
        options: serde_json::from_str(&options_str).unwrap_or_default(),
        recommended_option: r.get(18)?,
        lookup_meta: serde_json::from_str(&lookup_str).unwrap_or(serde_json::json!({})),
        resolution_source: r.get(20)?,
        resolution_choice: r.get(21)?,
        resolution_text: r.get(22)?,
        resolution_refs: serde_json::from_str(&refs_str).unwrap_or_default(),
        created_at: r.get(24)?,
        updated_at: r.get(25)?,
        resolved_at: r.get(26)?,
    })
}

pub(crate) fn row_to_taste_rule(r: &rusqlite::Row<'_>) -> rusqlite::Result<TasteRule> {
    let ctx: String = r.get(7)?;
    let strength: Option<String> = r.get(9)?;
    let quotes_str: String = r.get(15)?;
    let hist_str: String = r.get(16)?;
    Ok(TasteRule {
        id: r.get(0)?,
        dim_key: r.get(1)?,
        label: r.get(2)?,
        kind: DimensionKind::parse(&r.get::<_, String>(3)?),
        origin: DimensionOrigin::parse(&r.get::<_, String>(4)?),
        status: DimensionStatus::parse(&r.get::<_, String>(5)?),
        scope: PreferenceScope::parse(&r.get::<_, String>(6)?),
        context_id: if ctx.is_empty() { None } else { Some(ctx) },
        polarity: PreferencePolarity::parse(&r.get::<_, String>(8)?),
        strength: strength.map(|s| PreferenceStrength::parse(&s)),
        rule_summary: r.get(10)?,
        weight: r.get(11)?,
        evidence_count: r.get(12)?,
        revision: r.get(13)?,
        last_action_seq: r.get(14)?,
        quotes: serde_json::from_str(&quotes_str).unwrap_or_default(),
        superseded_history: serde_json::from_str(&hist_str).unwrap_or_default(),
        source_decision_id: r.get(17)?,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
        updated_at_ms: r.get(20)?,
    })
}

pub(crate) fn row_to_proposal(r: &rusqlite::Row<'_>) -> rusqlite::Result<RuleProposal> {
    let payload_str: String = r.get(10)?;
    Ok(RuleProposal {
        id: r.get(0)?,
        source_decision_id: r.get(1)?,
        target_kind: r.get(2)?,
        scope: PreferenceScope::parse(&r.get::<_, String>(3)?),
        context_id: r.get(4)?,
        dim_key: r.get(5)?,
        label: r.get(6)?,
        proposed_rule: r.get(7)?,
        target_path: r.get(8)?,
        source_quote: r.get(9)?,
        payload: serde_json::from_str(&payload_str).unwrap_or(serde_json::json!({})),
        status: r.get(11)?,
        applied_ref: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
    })
}

fn read_action_seq(conn: &Connection) -> Result<i64, DgateError> {
    let raw: String = conn.query_row(
        "SELECT value FROM meta_state WHERE key = 'action_seq'",
        [],
        |r| r.get(0),
    )?;
    Ok(raw.parse::<i64>().unwrap_or(0))
}

fn bump_action_seq_in_tx(tx: &Transaction<'_>) -> Result<i64, DgateError> {
    let curr = read_action_seq(tx)?;
    let next = curr + 1;
    tx.execute(
        "UPDATE meta_state SET value = ?1 WHERE key = 'action_seq'",
        params![next.to_string()],
    )?;
    Ok(next)
}

fn record_event_in_tx(
    tx: &Transaction<'_>,
    event_type: &str,
    entity_id: &str,
    actor: &str,
    payload: serde_json::Value,
    created_at: &str,
) -> Result<StreamEvent, DgateError> {
    let payload_json = serde_json::to_string(&payload)?;
    tx.execute(
        "INSERT INTO decision_events (event_type, entity_id, actor, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![event_type, entity_id, actor, payload_json, created_at],
    )?;
    let seq = tx.last_insert_rowid();
    Ok(StreamEvent {
        seq,
        event_type: event_type.to_string(),
        entity_id: entity_id.to_string(),
        actor: actor.to_string(),
        payload,
        created_at: created_at.to_string(),
    })
}

fn enqueue_outbox_in_tx(
    tx: &Transaction<'_>,
    dedup_key: &str,
    target_system: &str,
    action: &str,
    payload: &serde_json::Value,
    now: &str,
) -> Result<(), DgateError> {
    tx.execute(
        "INSERT OR IGNORE INTO sync_outbox (
            dedup_key, target_system, action, payload_json, state, attempts, next_attempt_at, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, 'pending', 0, ?5, ?5, ?5)",
        params![dedup_key, target_system, action, serde_json::to_string(payload)?, now],
    )?;
    Ok(())
}
