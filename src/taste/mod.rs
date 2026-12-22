pub mod grounding;
pub mod promoter;

use crate::config::TasteDecayConfig;
use crate::db::models::*;
use crate::db::{new_id, row_to_taste_rule, TASTE_COLS};
use crate::taste::grounding::{format_default_dimension_label, normalize_dimension_key};
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::HashMap;

pub const MAX_SUPERSEDED_HISTORY: usize = 3;

#[derive(Debug, Clone)]
pub struct TasteUpsertInput {
    pub dim_key: String,
    pub label: Option<String>,
    pub kind: DimensionKind,
    pub origin: DimensionOrigin,
    pub status: Option<DimensionStatus>,
    pub scope: PreferenceScope,
    pub context_id: Option<String>,
    pub polarity: PreferencePolarity,
    pub strength: Option<PreferenceStrength>,
    pub rule_summary: String,
    pub weight: Option<f64>,
    pub quote: Option<String>,
    pub supersede: bool,
    pub source_decision_id: Option<String>,
}

fn clamp_unit(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    v.clamp(0.0, 1.0)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn compute_recency_factor(
    age_actions: i64,
    age_ms: i64,
    scope: PreferenceScope,
    decay: &TasteDecayConfig,
) -> f64 {
    let safe_actions = (age_actions.max(0)) as f64;
    let safe_ms = (age_ms.max(0)) as f64;
    let (hl_actions, hl_ms, floor) = match scope {
        PreferenceScope::Session => (
            decay.session_half_life_actions,
            decay.session_half_life_minutes * 60_000.0,
            decay.session_floor,
        ),
        PreferenceScope::Context => (
            decay.context_half_life_actions,
            decay.context_half_life_hours * 3_600_000.0,
            decay.context_floor,
        ),
        PreferenceScope::User => (
            decay.user_half_life_actions,
            decay.user_half_life_hours * 3_600_000.0,
            decay.user_floor,
        ),
    };
    let action_decay = 0.5_f64.powf(safe_actions / hl_actions.max(1.0));
    let time_decay = 0.5_f64.powf(safe_ms / hl_ms.max(1.0));
    let combined = action_decay * time_decay;
    round3(combined.clamp(floor, 1.0))
}

pub fn compute_effective_weight(
    rule: &TasteRule,
    current_action_seq: i64,
    now_ms: i64,
    decay: &TasteDecayConfig,
) -> (f64, f64) {
    let age_actions = (current_action_seq - rule.last_action_seq).max(0);
    let age_ms = (now_ms - rule.updated_at_ms).max(0);
    let recency = compute_recency_factor(age_actions, age_ms, rule.scope, decay);
    let eff = round3(clamp_unit(rule.weight * recency));
    (eff, recency)
}

pub fn is_rule_muted(rule: &TasteRule) -> bool {
    rule.status == DimensionStatus::Superseded || rule.polarity == PreferencePolarity::Indifferent
}

pub fn is_session_expired(
    rule: &TasteRule,
    current_action_seq: i64,
    now_ms: i64,
    decay: &TasteDecayConfig,
) -> bool {
    if rule.scope != PreferenceScope::Session {
        return false;
    }
    let (_, recency) = compute_effective_weight(rule, current_action_seq, now_ms, decay);
    recency <= 0.05
}

fn matches_context_slot(
    rule: &TasteRule,
    active_context_id: Option<&str>,
    active_session_id: Option<&str>,
) -> bool {
    match rule.scope {
        PreferenceScope::User => true,
        PreferenceScope::Context => {
            active_context_id.is_some() && rule.context_id.as_deref() == active_context_id
        }
        PreferenceScope::Session => {
            active_session_id.is_some() && rule.context_id.as_deref() == active_session_id
        }
    }
}

/// Resolves effective live rules with `session > context > user` scope precedence,
/// mirroring `liquid-core/src/ontology.ts::resolveEffectiveDimensions`.
pub fn resolve_effective_rules(
    rules: &[TasteRule],
    active_context_id: Option<&str>,
    active_session_id: Option<&str>,
    current_action_seq: i64,
    now_ms: i64,
    decay: &TasteDecayConfig,
    live_only: bool,
) -> Vec<ResolvedTasteRule> {
    let mut by_key: HashMap<&str, Vec<&TasteRule>> = HashMap::new();
    for r in rules {
        if r.status == DimensionStatus::Retired {
            continue;
        }
        if live_only && r.status == DimensionStatus::Candidate {
            continue;
        }
        if !matches_context_slot(r, active_context_id, active_session_id) {
            continue;
        }
        by_key.entry(&r.dim_key).or_default().push(r);
    }

    let mut resolved = Vec::new();
    for (_key, mut group) in by_key {
        group.sort_by(|a, b| {
            b.scope
                .precedence()
                .cmp(&a.scope.precedence())
                .then_with(|| b.last_action_seq.cmp(&a.last_action_seq))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });

        let Some(winner_idx) = group
            .iter()
            .position(|r| !is_session_expired(r, current_action_seq, now_ms, decay))
        else {
            continue;
        };

        let winner = group[winner_idx];
        if is_rule_muted(winner) {
            continue;
        }

        let (effective_weight, recency_factor) =
            compute_effective_weight(winner, current_action_seq, now_ms, decay);

        let overridden_scopes: Vec<OverriddenScopeInfo> = group[winner_idx + 1..]
            .iter()
            .filter(|r| !is_rule_muted(r))
            .map(|r| OverriddenScopeInfo {
                scope: r.scope,
                polarity: r.polarity,
                strength: r.strength,
                quote: r.quotes.first().cloned(),
            })
            .collect();

        resolved.push(ResolvedTasteRule {
            rule: winner.clone(),
            effective_weight,
            recency_factor,
            overridden_scopes,
        });
    }

    resolved.sort_by(|a, b| {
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

    resolved
}

/// Upserts a rule in SQLite following `liquid-core`'s exact superseding, reinforcement, and
/// lossless snapshot rules (`ontology.ts::mergeDimensionUpsert`).
pub fn upsert_taste_rule_in_tx(
    tx: &Transaction<'_>,
    input: &TasteUpsertInput,
    decay: &TasteDecayConfig,
    action_seq: i64,
    now_iso: &str,
    now_ms: i64,
) -> Result<TasteRule, DgateError> {
    let clean_key = normalize_dimension_key(&input.dim_key);
    if clean_key.is_empty() {
        return Err(DgateError::BadRequest("empty dim_key".to_string()));
    }
    let clean_label: String = input
        .label
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(42).collect())
        .unwrap_or_else(|| format_default_dimension_label(&clean_key));

    let clean_quote: Option<String> = input
        .quote
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(140).collect());

    let ctx_slot = match input.scope {
        PreferenceScope::User => String::new(),
        PreferenceScope::Context | PreferenceScope::Session => {
            input.context_id.clone().unwrap_or_default()
        }
    };

    let existing: Option<TasteRule> = tx
        .query_row(
            &format!(
                "SELECT {} FROM taste_rules WHERE dim_key = ?1 AND scope = ?2 AND context_id = ?3",
                TASTE_COLS
            ),
            params![clean_key, input.scope.as_str(), ctx_slot],
            row_to_taste_rule,
        )
        .optional()?;

    if let Some(prev) = existing {
        let prev_muted = is_rule_muted(&prev);
        let incoming_muted = input.polarity == PreferencePolarity::Indifferent;

        if prev.status == DimensionStatus::Retired && input.status != Some(DimensionStatus::Retired) {
            let fresh_weight = if incoming_muted {
                0.0
            } else {
                input.weight.map(clamp_unit).unwrap_or(
                    if input.strength == Some(PreferenceStrength::Must) {
                        0.85
                    } else {
                        0.55
                    },
                )
            };
            let next_status = if incoming_muted {
                DimensionStatus::Superseded
            } else {
                input.status.unwrap_or(
                    if input.strength == Some(PreferenceStrength::Must) {
                        DimensionStatus::Live
                    } else {
                        DimensionStatus::Candidate
                    },
                )
            };
            let next_strength = if incoming_muted {
                None
            } else {
                Some(input.strength.unwrap_or(PreferenceStrength::Nice))
            };
            let quotes: Vec<String> = clean_quote.into_iter().collect();
            tx.execute(
                "UPDATE taste_rules
                 SET label=?1, kind=?2, origin=?3, status=?4, polarity=?5, strength=?6,
                     rule_summary=?7, weight=?8, evidence_count=1, revision=?9,
                     last_action_seq=?10, quotes_json=?11, source_decision_id=?12,
                     updated_at=?13, updated_at_ms=?14
                 WHERE id=?15",
                params![
                    clean_label,
                    input.kind.as_str(),
                    input.origin.as_str(),
                    next_status.as_str(),
                    input.polarity.as_str(),
                    next_strength.map(|s| s.as_str()),
                    input.rule_summary,
                    round3(fresh_weight),
                    prev.revision + 1,
                    action_seq,
                    serde_json::to_string(&quotes)?,
                    input.source_decision_id,
                    now_iso,
                    now_ms,
                    prev.id,
                ],
            )?;
        } else if prev_muted && incoming_muted {
            let mut quotes = prev.quotes.clone();
            if let Some(q) = clean_quote {
                if !quotes.contains(&q) {
                    quotes.insert(0, q);
                    quotes.truncate(3);
                }
            }
            tx.execute(
                "UPDATE taste_rules
                 SET last_action_seq=?1, quotes_json=?2, updated_at=?3, updated_at_ms=?4
                 WHERE id=?5",
                params![
                    action_seq,
                    serde_json::to_string(&quotes)?,
                    now_iso,
                    now_ms,
                    prev.id,
                ],
            )?;
        } else {
            let is_contradiction = input.supersede
                || incoming_muted
                || (prev_muted && !incoming_muted)
                || input.polarity != prev.polarity;

            if is_contradiction {
                let mut next_history = prev.superseded_history.clone();
                if !prev_muted {
                    next_history.insert(
                        0,
                        SupersededSnapshot {
                            revision: prev.revision,
                            label: prev.label.clone(),
                            status: prev.status,
                            weight: prev.weight,
                            polarity: Some(prev.polarity),
                            strength: prev.strength,
                            rule_summary: Some(prev.rule_summary.clone()),
                            quote: prev.quotes.first().cloned(),
                            superseded_at_ms: now_ms,
                        },
                    );
                    next_history.truncate(MAX_SUPERSEDED_HISTORY);
                }

                let fresh_weight = if incoming_muted {
                    0.0
                } else {
                    input.weight.map(clamp_unit).unwrap_or(
                        if input.strength == Some(PreferenceStrength::Must) {
                            0.85
                        } else {
                            0.65
                        },
                    )
                };
                let next_status = if incoming_muted {
                    DimensionStatus::Superseded
                } else if input.status == Some(DimensionStatus::Retired) {
                    DimensionStatus::Retired
                } else {
                    DimensionStatus::Live
                };
                let next_strength = if incoming_muted {
                    None
                } else {
                    Some(input.strength.unwrap_or(PreferenceStrength::Nice))
                };
                let quotes = match clean_quote {
                    Some(q) => vec![q],
                    None => prev.quotes.into_iter().take(1).collect(),
                };

                tx.execute(
                    "UPDATE taste_rules
                     SET label=?1, status=?2, polarity=?3, strength=?4, rule_summary=?5,
                         weight=?6, evidence_count=1, revision=?7, last_action_seq=?8,
                         quotes_json=?9, superseded_history_json=?10,
                         source_decision_id=COALESCE(?11, source_decision_id),
                         updated_at=?12, updated_at_ms=?13
                     WHERE id=?14",
                    params![
                        clean_label,
                        next_status.as_str(),
                        input.polarity.as_str(),
                        next_strength.map(|s| s.as_str()),
                        input.rule_summary,
                        round3(fresh_weight),
                        prev.revision + 1,
                        action_seq,
                        serde_json::to_string(&quotes)?,
                        serde_json::to_string(&next_history)?,
                        input.source_decision_id,
                        now_iso,
                        now_ms,
                        prev.id,
                    ],
                )?;
            } else {
                let next_evidence = prev.evidence_count + 1;
                let mut quotes = prev.quotes.clone();
                if let Some(q) = clean_quote {
                    if !quotes.contains(&q) {
                        quotes.insert(0, q);
                        quotes.truncate(3);
                    }
                }
                let next_status = if input.status == Some(DimensionStatus::Retired) {
                    DimensionStatus::Retired
                } else if input.status == Some(DimensionStatus::Live)
                    || prev.status == DimensionStatus::Live
                    || next_evidence >= 2
                {
                    DimensionStatus::Live
                } else {
                    DimensionStatus::Candidate
                };

                let (decayed_prev_weight, _) =
                    compute_effective_weight(&prev, action_seq, now_ms, decay);
                let reinforced_weight = match input.weight {
                    Some(w) => decayed_prev_weight.max(clamp_unit(w)),
                    None => {
                        decayed_prev_weight.max(prev.weight * 0.85)
                            + if input.strength == Some(PreferenceStrength::Must) {
                                0.15
                            } else {
                                0.10
                            }
                    }
                };
                let next_strength = if input.strength == Some(PreferenceStrength::Must)
                    || prev.strength == Some(PreferenceStrength::Must)
                {
                    Some(PreferenceStrength::Must)
                } else {
                    input.strength.or(prev.strength)
                };
                let summary = if input.rule_summary.trim().is_empty() {
                    prev.rule_summary
                } else {
                    input.rule_summary.clone()
                };

                tx.execute(
                    "UPDATE taste_rules
                     SET status=?1, polarity=?2, strength=?3, rule_summary=?4,
                         weight=?5, evidence_count=?6, last_action_seq=?7,
                         quotes_json=?8, updated_at=?9, updated_at_ms=?10
                     WHERE id=?11",
                    params![
                        next_status.as_str(),
                        input.polarity.as_str(),
                        next_strength.map(|s| s.as_str()),
                        summary,
                        round3(clamp_unit(reinforced_weight)),
                        next_evidence,
                        action_seq,
                        serde_json::to_string(&quotes)?,
                        now_iso,
                        now_ms,
                        prev.id,
                    ],
                )?;
            }
        }

        let updated = tx.query_row(
            &format!("SELECT {} FROM taste_rules WHERE id = ?1", TASTE_COLS),
            params![prev.id],
            row_to_taste_rule,
        )?;
        Ok(updated)
    } else {
        let id = new_id("rule");
        let is_muted = input.polarity == PreferencePolarity::Indifferent;
        let initial_weight = if is_muted {
            0.0
        } else {
            input.weight.map(clamp_unit).unwrap_or(
                if input.strength == Some(PreferenceStrength::Must) {
                    0.85
                } else {
                    0.55
                },
            )
        };
        let status = if is_muted {
            DimensionStatus::Superseded
        } else {
            input.status.unwrap_or(
                if input.strength == Some(PreferenceStrength::Must) {
                    DimensionStatus::Live
                } else {
                    DimensionStatus::Candidate
                },
            )
        };
        let strength = if is_muted { None } else { input.strength };
        let quotes: Vec<String> = clean_quote.into_iter().collect();

        tx.execute(
            "INSERT INTO taste_rules (
                id, dim_key, label, kind, origin, status, scope, context_id,
                polarity, strength, rule_summary, weight, evidence_count, revision,
                last_action_seq, quotes_json, superseded_history_json, source_decision_id,
                created_at, updated_at, updated_at_ms
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, 1, 1,
                ?13, ?14, '[]', ?15,
                ?16, ?16, ?17
            )",
            params![
                id,
                clean_key,
                clean_label,
                input.kind.as_str(),
                input.origin.as_str(),
                status.as_str(),
                input.scope.as_str(),
                ctx_slot,
                input.polarity.as_str(),
                strength.map(|s| s.as_str()),
                input.rule_summary,
                round3(initial_weight),
                action_seq,
                serde_json::to_string(&quotes)?,
                input.source_decision_id,
                now_iso,
                now_ms,
            ],
        )?;

        let inserted = tx.query_row(
            &format!("SELECT {} FROM taste_rules WHERE id = ?1", TASTE_COLS),
            params![id],
            row_to_taste_rule,
        )?;
        Ok(inserted)
    }
}
