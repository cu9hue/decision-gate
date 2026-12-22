use crate::db::models::*;
use crate::db::now_ms;
use crate::gate::{AskDecisionRequest, DecisionGate};
use crate::mcp::handler::{handle_mcp_rpc, JsonRpcRequest};
use crate::taste::promoter::ApproveProposalOverrides;
use crate::taste::{compute_effective_weight, is_rule_muted, is_session_expired, resolve_effective_rules, TasteUpsertInput};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use subtle::ConstantTimeEq;

#[derive(Clone)]
pub struct AppState {
    pub gate: Arc<DecisionGate>,
    /// Human Control Plane token — accepted ONLY on `/v1/*`.
    pub control_token: String,
    /// Agent MCP token — accepted ONLY on `/mcp`, strictly rejected on `/v1/*`.
    pub agent_token: String,
    pub tailscale_user: Option<String>,
    pub ui_dir: Option<PathBuf>,
}

pub fn build_router(state: AppState) -> Router {
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/mcp", post(mcp_endpoint))
        .route("/v1/status", get(get_status))
        .route("/v1/events", get(stream_events))
        .route("/v1/inbox", get(get_inbox))
        .route("/v1/decisions", post(create_decision_http))
        .route("/v1/decisions/{id}", get(get_decision))
        .route("/v1/decisions/{id}/resolve", post(resolve_decision))
        .route("/v1/decisions/{id}/override", post(override_decision))
        .route("/v1/apo/approvals/{id}/decide", post(decide_apo_approval))
        .route("/v1/bloom/tags/{id}/resolve", post(resolve_bloom_tag))
        .route("/v1/radar", get(get_radar))
        .route("/v1/radar/halt", post(halt_radar))
        .route("/v1/radar/resume", post(resume_radar))
        .route("/v1/proposals", get(list_proposals))
        .route("/v1/proposals/{id}/approve", post(approve_proposal_http))
        .route("/v1/proposals/{id}/dismiss", post(dismiss_proposal_http))
        .route("/v1/taste", get(list_taste))
        .route("/v1/taste/{id}/supersede", post(supersede_taste))
        .route("/v1/taste/{id}/restore", post(restore_taste))
        .route("/v1/outbox/requeue", post(requeue_outbox));

    if state.ui_dir.is_some() {
        router = router
            .route("/", get(serve_ui_index))
            .route("/{*path}", get(serve_ui_asset));
    }

    router.with_state(state)
}

fn ct_eq_bearer(headers: &HeaderMap, expected_token: &str) -> bool {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    let a = expected_token.as_bytes();
    let b = provided.as_bytes();
    !a.is_empty() && a.len() == b.len() && bool::from(a.ct_eq(b))
}

fn verify_control_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if !ct_eq_bearer(headers, &state.control_token) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid or missing control bearer token" })),
        )
            .into_response());
    }
    if let Some(ref required_user) = state.tailscale_user {
        let ts_login = headers
            .get("tailscale-user-login")
            .and_then(|v| v.to_str().ok());
        if ts_login != Some(required_user.as_str()) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "missing or mismatched Tailscale-User-Login header" })),
            )
                .into_response());
        }
    }
    Ok(())
}

fn verify_agent_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if !ct_eq_bearer(headers, &state.agent_token) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid or missing agent bearer token" })),
        )
            .into_response());
    }
    Ok(())
}

fn err_response(err: DgateError) -> Response {
    let status = match &err {
        DgateError::BadRequest(_) => StatusCode::BAD_REQUEST,
        DgateError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        DgateError::NotFound(_) => StatusCode::NOT_FOUND,
        DgateError::Conflict(_) => StatusCode::CONFLICT,
        DgateError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "service": "dgate", "version": env!("CARGO_PKG_VERSION") }))
}

async fn mcp_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    if let Err(r) = verify_agent_auth(&state, &headers) {
        return r;
    }
    Json(handle_mcp_rpc(state.gate.clone(), req).await).into_response()
}

async fn get_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let seq = state.gate.db.current_event_seq().unwrap_or(0);
    let (outbox_pending, outbox_dlq) = state.gate.db.outbox_counts().unwrap_or((0, 0));
    let pending_decisions = state
        .gate
        .db
        .list_decisions(Some(&["pending_human"]), None, 200)
        .map(|v| v.len())
        .unwrap_or(0);
    let pending_proposals = state
        .gate
        .db
        .list_proposals(Some("pending"), 200)
        .map(|v| v.len())
        .unwrap_or(0);

    Json(json!({
        "service": "dgate",
        "version": env!("CARGO_PKG_VERSION"),
        "current_event_seq": seq,
        "pending_decisions": pending_decisions,
        "pending_proposals": pending_proposals,
        "outbox_pending": outbox_pending,
        "outbox_dead_letter": outbox_dlq,
        "integrations": {
            "apo": state.gate.apo.is_some(),
            "bloom": state.gate.bloom.is_some(),
            "second_brain": state.gate.second_brain.is_some(),
            "telegram": state.gate.config.telegram.is_some(),
        }
    }))
    .into_response()
}

#[derive(Deserialize)]
struct EventsQuery {
    last_event_id: Option<i64>,
}

async fn stream_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Response> {
    verify_control_auth(&state, &headers)?;
    let header_seq = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok());
    let cursor = q.last_event_id.or(header_seq).unwrap_or(0);
    let rx = state.gate.db.subscribe();
    let backlog = state.gate.db.events_since(cursor, 200).unwrap_or_default();

    let stream = futures_util::stream::unfold(
        (backlog.into_iter(), cursor, rx),
        |(mut iter, mut last_seq, mut rx)| async move {
            if let Some(ev) = iter.next() {
                last_seq = last_seq.max(ev.seq);
                let sse_ev = Event::default()
                    .id(ev.seq.to_string())
                    .event(&ev.event_type)
                    .data(serde_json::to_string(&ev).unwrap_or_default());
                return Some((Ok(sse_ev), (iter, last_seq, rx)));
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if ev.seq <= last_seq {
                            continue;
                        }
                        last_seq = ev.seq;
                        let sse_ev = Event::default()
                            .id(ev.seq.to_string())
                            .event(&ev.event_type)
                            .data(serde_json::to_string(&ev).unwrap_or_default());
                        return Some((Ok(sse_ev), (iter, last_seq, rx)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let sse_ev = Event::default()
                            .event("resync_required")
                            .data(json!({ "last_seq": last_seq }).to_string());
                        return Some((Ok(sse_ev), (iter, last_seq, rx)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15))))
}

#[derive(Deserialize)]
struct InboxQuery {
    project: Option<String>,
}

async fn get_inbox(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let decisions = match state.gate.db.list_decisions(
        Some(&["pending_human", "checkpoint_open"]),
        q.project.as_deref(),
        100,
    ) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    let (apo_res, bloom_res) = tokio::join!(
        async {
            match &state.gate.apo {
                Some(apo) => match apo.list_pending_approvals().await {
                    Ok(list) => (list, None),
                    Err(e) => (vec![], Some(e.to_string())),
                },
                None => (vec![], None),
            }
        },
        async {
            match &state.gate.bloom {
                Some(bloom) => match bloom
                    .list_operator_tags(
                        &state.gate.config.server.operator_handle,
                        q.project.as_deref(),
                    )
                    .await
                {
                    Ok(list) => (list, None),
                    Err(e) => (vec![], Some(e.to_string())),
                },
                None => (vec![], None),
            }
        }
    );
    let (apo_approvals, apo_error) = apo_res;
    let tracked_tag_ids: std::collections::HashSet<i64> = decisions
        .iter()
        .filter_map(|d| d.bloom_tag_id.as_deref().and_then(|s| s.parse::<i64>().ok()))
        .collect();
    let (raw_bloom_tags, bloom_error) = bloom_res;
    let bloom_tags: Vec<_> = raw_bloom_tags
        .into_iter()
        .filter(|t| !tracked_tag_ids.contains(&t.tag_id) && !t.note.starts_with("[dgate "))
        .collect();

    let pending_proposals = state
        .gate
        .db
        .list_proposals(Some("pending"), 50)
        .unwrap_or_default();

    Json(json!({
        "decisions": decisions,
        "apo_approvals": apo_approvals,
        "apo_error": apo_error,
        "bloom_tags": bloom_tags,
        "bloom_error": bloom_error,
        "proposals": pending_proposals,
    }))
    .into_response()
}

async fn create_decision_http(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AskDecisionRequest>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    match state.gate.ask_decision(req).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => err_response(e),
    }
}

async fn get_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    match state.gate.db.get_decision(&id) {
        Ok(Some(dec)) => Json(dec).into_response(),
        Ok(None) => err_response(DgateError::NotFound(format!("decision {} not found", id))),
        Err(e) => err_response(e),
    }
}

#[derive(Deserialize)]
struct ResolveBody {
    version: i64,
    #[serde(default)]
    choice: Option<String>,
    #[serde(default)]
    reply_text: String,
}

async fn resolve_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ResolveBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    // Spawn so a dropped mobile connection cannot cancel decision resolution or extraction.
    let gate = state.gate.clone();
    let handle = tokio::spawn(async move {
        gate.resolve_or_override(&id, body.version, false, body.choice, body.reply_text, false)
            .await
    });
    match handle.await {
        Ok(Ok(res)) => Json(res).into_response(),
        Ok(Err(e)) => err_response(e),
        Err(e) => err_response(DgateError::Internal(format!("resolve task failed: {}", e))),
    }
}

#[derive(Deserialize)]
struct OverrideBody {
    version: i64,
    instruction: String,
    #[serde(default)]
    halt_agent: bool,
}

async fn override_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<OverrideBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    if body.halt_agent {
        let Some(ref apo) = state.gate.apo else {
            return err_response(DgateError::BadRequest(
                "cannot halt agent: apo client not configured".into(),
            ));
        };
        let dec = match state.gate.db.get_decision(&id) {
            Ok(Some(d)) => d,
            Ok(None) => return err_response(DgateError::NotFound(format!("decision {} not found", id))),
            Err(e) => return err_response(e),
        };
        let Some(ref agent_id) = dec.apo_agent_id else {
            return err_response(DgateError::BadRequest(
                "cannot halt agent: decision has no apo_agent_id".into(),
            ));
        };
        let scope = format!("agent:{}", agent_id);
        if let Err(e) = apo
            .halt(&scope, &format!("Operator overrode checkpoint {}", id))
            .await
        {
            return err_response(DgateError::Internal(format!("apo halt failed: {}", e)));
        }
        state.gate.db.emit_external_event(
            "radar_changed",
            &scope,
            "human",
            json!({ "action": "halt", "scope": scope }),
        );
    }

    // If the agent was halted above, skip enqueuing an APO message that APO would reject.
    let gate = state.gate.clone();
    let skip_apo = body.halt_agent;
    let handle = tokio::spawn(async move {
        gate.resolve_or_override(
            &id,
            body.version,
            true,
            Some("override".to_string()),
            body.instruction,
            skip_apo,
        )
        .await
    });
    match handle.await {
        Ok(Ok(res)) => Json(res).into_response(),
        Ok(Err(e)) => err_response(e),
        Err(e) => err_response(DgateError::Internal(format!("override task failed: {}", e))),
    }
}

#[derive(Deserialize)]
struct ApoApproveBody {
    approve: bool,
    #[serde(default)]
    payload: Value,
}

async fn decide_apo_approval(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<ApoApproveBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let Some(ref apo) = state.gate.apo else {
        return err_response(DgateError::BadRequest("apo client not configured".into()));
    };
    match apo.decide_approval(&id, body.approve, body.payload).await {
        Ok(v) => {
            state.gate.db.emit_external_event(
                "apo_approval_decided",
                &id,
                "human",
                json!({ "approve": body.approve }),
            );
            Json(v).into_response()
        }
        Err(e) => err_response(DgateError::Internal(e.to_string())),
    }
}

#[derive(Deserialize, Default)]
struct ResolveBloomTagBody {
    #[serde(default)]
    issue_key: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

async fn resolve_bloom_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Option<Json<ResolveBloomTagBody>>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let Some(ref bloom) = state.gate.bloom else {
        return err_response(DgateError::BadRequest("bloom client not configured".into()));
    };
    let b = body.map(|Json(v)| v).unwrap_or_default();
    if let (Some(issue_key), Some(note)) = (
        b.issue_key.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        b.note.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        if let Err(e) = bloom.add_note(issue_key, note, "comment").await {
            return err_response(DgateError::Internal(format!("bloom add_note failed: {}", e)));
        }
    }
    match bloom.resolve_person_tag(id).await {
        Ok(v) => {
            state.gate.db.emit_external_event(
                "bloom_tag_resolved",
                &id.to_string(),
                "human",
                json!({ "tag_id": id, "issue_key": b.issue_key }),
            );
            Json(v).into_response()
        }
        Err(e) => err_response(DgateError::Internal(e.to_string())),
    }
}

async fn get_radar(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let (peers, active_halts, apo_error) = match &state.gate.apo {
        Some(apo) => {
            let (p_res, h_res) = tokio::join!(apo.refresh_peers(), apo.refresh_halts());
            let err = p_res
                .as_ref()
                .err()
                .or_else(|| h_res.as_ref().err())
                .map(|e| e.to_string());
            (
                p_res.unwrap_or_else(|_| apo.cached_peers()),
                h_res.unwrap_or_else(|_| apo.cached_halts()),
                err,
            )
        }
        None => (vec![], vec![], None),
    };
    let active_decisions = state
        .gate
        .db
        .list_decisions(Some(&["pending_human", "checkpoint_open"]), None, 100)
        .unwrap_or_default();
    let bloom_issues = match &state.gate.bloom {
        Some(b) => b.list_active_issues().await.ok(),
        None => None,
    };
    Json(json!({
        "peers": peers,
        "active_halts": active_halts,
        "apo_error": apo_error,
        "active_decisions": active_decisions,
        "bloom_issues": bloom_issues,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct HaltBody {
    scope: String,
    #[serde(default = "default_halt_reason")]
    reason: String,
}
fn default_halt_reason() -> String {
    "Halted from dgate".to_string()
}

async fn halt_radar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<HaltBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let Some(ref apo) = state.gate.apo else {
        return err_response(DgateError::BadRequest("apo client not configured".into()));
    };
    match apo.halt(&body.scope, &body.reason).await {
        Ok(v) => {
            state.gate.db.emit_external_event(
                "radar_changed",
                &body.scope,
                "human",
                json!({ "action": "halt", "scope": body.scope }),
            );
            Json(v).into_response()
        }
        Err(e) => err_response(DgateError::Internal(e.to_string())),
    }
}

#[derive(Deserialize)]
struct ResumeBody {
    scope: String,
}

async fn resume_radar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ResumeBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let Some(ref apo) = state.gate.apo else {
        return err_response(DgateError::BadRequest("apo client not configured".into()));
    };
    match apo.resume(&body.scope).await {
        Ok(v) => {
            state.gate.db.emit_external_event(
                "radar_changed",
                &body.scope,
                "human",
                json!({ "action": "resume", "scope": body.scope }),
            );
            Json(v).into_response()
        }
        Err(e) => err_response(DgateError::Internal(e.to_string())),
    }
}

#[derive(Deserialize)]
struct ProposalsQuery {
    status: Option<String>,
}

async fn list_proposals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ProposalsQuery>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let st = q.status.as_deref().or(Some("pending"));
    match state.gate.db.list_proposals(st, 100) {
        Ok(items) => Json(json!({ "proposals": items })).into_response(),
        Err(e) => err_response(e),
    }
}

#[derive(Deserialize, Default)]
struct ApproveProposalBody {
    scope: Option<PreferenceScope>,
    target_kind: Option<String>,
    context_id: Option<String>,
    proposed_rule: Option<String>,
    target_path: Option<String>,
}

async fn approve_proposal_http(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<ApproveProposalBody>>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let b = body.map(|Json(v)| v).unwrap_or_default();
    let overrides = ApproveProposalOverrides {
        scope: b.scope,
        target_kind: b.target_kind,
        context_id: b.context_id,
        proposed_rule: b.proposed_rule,
        target_path: b.target_path,
    };
    match state.gate.approve_ghost_proposal(&id, &overrides).await {
        Ok(p) => Json(p).into_response(),
        Err(e) => err_response(e),
    }
}

async fn dismiss_proposal_http(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    match state.gate.dismiss_ghost_proposal(&id) {
        Ok(p) => Json(p).into_response(),
        Err(e) => err_response(e),
    }
}

#[derive(Deserialize)]
struct TasteQuery {
    project: Option<String>,
    session: Option<String>,
    all: Option<bool>,
}

async fn list_taste(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TasteQuery>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let rules = match state.gate.db.list_taste_rules(q.all.unwrap_or(false)) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    let seq = state.gate.db.action_seq().unwrap_or(0);
    let ts_ms = now_ms();
    let decay = &state.gate.config.taste.decay;

    let resolved = if q.project.is_some() {
        resolve_effective_rules(
            &rules,
            q.project.as_deref(),
            q.session.as_deref(),
            seq,
            ts_ms,
            decay,
            false,
        )
    } else {
        let mut all_resolved: Vec<ResolvedTasteRule> = rules
            .iter()
            .filter(|r| {
                r.status != DimensionStatus::Retired
                    && !is_rule_muted(r)
                    && !is_session_expired(r, seq, ts_ms, decay)
            })
            .map(|r| {
                let (effective_weight, recency_factor) =
                    compute_effective_weight(r, seq, ts_ms, decay);
                ResolvedTasteRule {
                    rule: r.clone(),
                    effective_weight,
                    recency_factor,
                    overridden_scopes: vec![],
                }
            })
            .collect();
        all_resolved.sort_by(|a, b| {
            let a_must = i32::from(a.rule.strength == Some(PreferenceStrength::Must));
            let b_must = i32::from(b.rule.strength == Some(PreferenceStrength::Must));
            b_must
                .cmp(&a_must)
                .then_with(|| {
                    b.effective_weight
                        .partial_cmp(&a.effective_weight)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.rule.updated_at_ms.cmp(&a.rule.updated_at_ms))
        });
        all_resolved
    };

    let muted: Vec<TasteRule> = rules
        .iter()
        .filter(|r| {
            r.status != DimensionStatus::Retired
                && is_rule_muted(r)
                && !is_session_expired(r, seq, ts_ms, decay)
        })
        .cloned()
        .collect();

    Json(json!({ "effective": resolved, "muted": muted, "raw": rules })).into_response()
}

#[derive(Deserialize)]
struct SupersedeBody {
    polarity: PreferencePolarity,
    #[serde(default)]
    strength: Option<PreferenceStrength>,
    #[serde(default)]
    rule_summary: String,
    #[serde(default)]
    quote: Option<String>,
}

async fn supersede_taste(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SupersedeBody>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    let existing = match state.gate.db.get_taste_rule(&id) {
        Ok(Some(r)) => r,
        Ok(None) => return err_response(DgateError::NotFound(format!("taste rule {} not found", id))),
        Err(e) => return err_response(e),
    };
    let input = TasteUpsertInput {
        dim_key: existing.dim_key,
        label: Some(existing.label),
        kind: existing.kind,
        origin: existing.origin,
        status: None,
        scope: existing.scope,
        context_id: existing.context_id,
        polarity: body.polarity,
        strength: body.strength,
        rule_summary: if body.rule_summary.trim().is_empty() {
            existing.rule_summary
        } else {
            body.rule_summary
        },
        weight: None,
        quote: body.quote,
        supersede: true,
        source_decision_id: existing.source_decision_id,
    };
    match state
        .gate
        .db
        .upsert_taste_rule(&input, &state.gate.config.taste.decay, "human")
    {
        Ok(r) => Json(r).into_response(),
        Err(e) => err_response(e),
    }
}

async fn restore_taste(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    match state.gate.db.restore_taste_rule(&id, "human") {
        Ok(restored) => Json(json!({ "restored": restored })).into_response(),
        Err(e) => err_response(e),
    }
}

async fn requeue_outbox(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = verify_control_auth(&state, &headers) {
        return r;
    }
    match state.gate.db.requeue_dead_letters() {
        Ok(requeued) => Json(json!({ "requeued": requeued })).into_response(),
        Err(e) => err_response(e),
    }
}

fn content_type_for_path(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

async fn serve_ui_index(State(state): State<AppState>) -> Response {
    serve_ui_file(state.ui_dir.as_deref(), "index.html")
}

async fn serve_ui_asset(State(state): State<AppState>, Path(path): Path<String>) -> Response {
    if path.starts_with("v1/") || path == "mcp" || path == "health" {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_ui_file(state.ui_dir.as_deref(), &path)
}

fn serve_ui_file(ui_dir: Option<&std::path::Path>, rel_path: &str) -> Response {
    let Some(root) = ui_dir else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(canonical_root) = root.canonicalize() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let clean_rel = rel_path.trim_start_matches('/');
    let candidate = if clean_rel.is_empty() {
        canonical_root.join("index.html")
    } else {
        canonical_root.join(clean_rel)
    };

    let resolved = match candidate.canonicalize() {
        Ok(p) if p.starts_with(&canonical_root) && p.is_file() => p,
        _ => {
            if clean_rel.contains('.') {
                return StatusCode::NOT_FOUND.into_response();
            }
            match canonical_root.join("index.html").canonicalize() {
                Ok(idx) if idx.starts_with(&canonical_root) && idx.is_file() => idx,
                _ => return StatusCode::NOT_FOUND.into_response(),
            }
        }
    };

    let Ok(bytes) = std::fs::read(&resolved) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mime = content_type_for_path(&resolved);
    let cache = if resolved.file_name().and_then(|n| n.to_str()) == Some("index.html") {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)],
        bytes,
    )
        .into_response()
}
