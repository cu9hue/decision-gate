use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DgateError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<rusqlite::Error> for DgateError {
    fn from(e: rusqlite::Error) -> Self {
        DgateError::Internal(format!("sqlite error: {}", e))
    }
}

impl From<serde_json::Error> for DgateError {
    fn from(e: serde_json::Error) -> Self {
        DgateError::Internal(format!("json error: {}", e))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecisionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub client_req_scope: Option<String>,
    pub client_req_id: Option<String>,
    pub client_req_hash: Option<String>,
    pub project_key: Option<String>,
    pub bloom_issue_key: Option<String>,
    pub bloom_tag_id: Option<String>,
    pub apo_agent_id: Option<String>,
    pub apo_thread_id: Option<String>,
    pub session_id: Option<String>,
    pub tainted: bool,
    pub risk_tier: u8,
    pub escalation_reason: String,
    pub state: String,
    pub version: i64,
    pub question: String,
    pub context_summary: Option<String>,
    pub options: Vec<DecisionOption>,
    pub recommended_option: Option<String>,
    pub lookup_meta: serde_json::Value,
    pub resolution_source: Option<String>,
    pub resolution_choice: Option<String>,
    pub resolution_text: Option<String>,
    pub resolution_refs: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewDecision {
    pub id: String,
    pub client_req_scope: Option<String>,
    pub client_req_id: Option<String>,
    pub client_req_hash: Option<String>,
    pub project_key: Option<String>,
    pub bloom_issue_key: Option<String>,
    pub apo_agent_id: Option<String>,
    pub apo_thread_id: Option<String>,
    pub session_id: Option<String>,
    pub tainted: bool,
    pub risk_tier: u8,
    pub escalation_reason: String,
    pub state: String,
    pub question: String,
    pub context_summary: Option<String>,
    pub options: Vec<DecisionOption>,
    pub recommended_option: Option<String>,
    pub lookup_meta: serde_json::Value,
    pub resolution_source: Option<String>,
    pub resolution_choice: Option<String>,
    pub resolution_text: Option<String>,
    pub resolution_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    pub seq: i64,
    pub event_type: String,
    pub entity_id: String,
    pub actor: String,
    pub payload: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DimensionKind {
    Bool,
    Number,
    Enum,
}

impl DimensionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            DimensionKind::Bool => "bool",
            DimensionKind::Number => "number",
            DimensionKind::Enum => "enum",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "number" => DimensionKind::Number,
            "enum" => DimensionKind::Enum,
            _ => DimensionKind::Bool,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DimensionOrigin {
    Seed,
    Discovered,
}

impl DimensionOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            DimensionOrigin::Seed => "seed",
            DimensionOrigin::Discovered => "discovered",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "seed" => DimensionOrigin::Seed,
            _ => DimensionOrigin::Discovered,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DimensionStatus {
    Candidate,
    Live,
    Superseded,
    Retired,
}

impl DimensionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            DimensionStatus::Candidate => "candidate",
            DimensionStatus::Live => "live",
            DimensionStatus::Superseded => "superseded",
            DimensionStatus::Retired => "retired",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "candidate" => DimensionStatus::Candidate,
            "live" => DimensionStatus::Live,
            "superseded" => DimensionStatus::Superseded,
            "retired" => DimensionStatus::Retired,
            _ => DimensionStatus::Candidate,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceScope {
    User,
    Context,
    Session,
}

impl PreferenceScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreferenceScope::User => "user",
            PreferenceScope::Context => "context",
            PreferenceScope::Session => "session",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "user" => PreferenceScope::User,
            "session" => PreferenceScope::Session,
            _ => PreferenceScope::Context,
        }
    }

    pub fn precedence(&self) -> u8 {
        match self {
            PreferenceScope::User => 1,
            PreferenceScope::Context => 2,
            PreferenceScope::Session => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreferencePolarity {
    Want,
    Avoid,
    Indifferent,
}

impl PreferencePolarity {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreferencePolarity::Want => "want",
            PreferencePolarity::Avoid => "avoid",
            PreferencePolarity::Indifferent => "indifferent",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "avoid" => PreferencePolarity::Avoid,
            "indifferent" => PreferencePolarity::Indifferent,
            _ => PreferencePolarity::Want,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceStrength {
    Must,
    Nice,
}

impl PreferenceStrength {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreferenceStrength::Must => "must",
            PreferenceStrength::Nice => "nice",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "must" => PreferenceStrength::Must,
            _ => PreferenceStrength::Nice,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SupersededSnapshot {
    pub revision: i64,
    pub label: String,
    pub status: DimensionStatus,
    pub weight: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polarity: Option<PreferencePolarity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength: Option<PreferenceStrength>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    pub superseded_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TasteRule {
    pub id: String,
    pub dim_key: String,
    pub label: String,
    pub kind: DimensionKind,
    pub origin: DimensionOrigin,
    pub status: DimensionStatus,
    pub scope: PreferenceScope,
    pub context_id: Option<String>,
    pub polarity: PreferencePolarity,
    pub strength: Option<PreferenceStrength>,
    pub rule_summary: String,
    pub weight: f64,
    pub evidence_count: i64,
    pub revision: i64,
    pub last_action_seq: i64,
    pub quotes: Vec<String>,
    pub superseded_history: Vec<SupersededSnapshot>,
    pub source_decision_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverriddenScopeInfo {
    pub scope: PreferenceScope,
    pub polarity: PreferencePolarity,
    pub strength: Option<PreferenceStrength>,
    pub quote: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTasteRule {
    pub rule: TasteRule,
    pub effective_weight: f64,
    pub recency_factor: f64,
    pub overridden_scopes: Vec<OverriddenScopeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleProposal {
    pub id: String,
    pub source_decision_id: String,
    pub target_kind: String, // 'taste_rule' | 'bloom_decision' | 'second_brain_capture' | 'skill_patch'
    pub scope: PreferenceScope,
    pub context_id: Option<String>,
    pub dim_key: String,
    pub label: String,
    pub proposed_rule: String,
    pub target_path: Option<String>,
    pub source_quote: String,
    pub payload: serde_json::Value,
    pub status: String, // 'pending' | 'approved' | 'dismissed' | 'failed'
    pub applied_ref: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewRuleProposal {
    pub id: String,
    pub source_decision_id: String,
    pub target_kind: String,
    pub scope: PreferenceScope,
    pub context_id: Option<String>,
    pub dim_key: String,
    pub label: String,
    pub proposed_rule: String,
    pub target_path: Option<String>,
    pub source_quote: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: i64,
    pub dedup_key: String,
    pub target_system: String,
    pub action: String,
    pub payload: serde_json::Value,
    pub state: String,
    pub attempts: i64,
    pub next_attempt_at: String,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
