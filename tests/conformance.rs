use decision_gate::config::TasteDecayConfig;
use decision_gate::db::models::*;
use decision_gate::db::Database;
use decision_gate::taste::grounding::{
    normalize_dimension_key, quote_contains_number, validate_grounded_preference, verify_quote,
};
use decision_gate::taste::{compute_recency_factor, resolve_effective_rules, TasteUpsertInput};
use serde::Deserialize;

#[derive(Deserialize)]
struct Fixtures {
    normalize_dimension_key: Vec<NormCase>,
    verify_quote: Vec<QuoteCase>,
    quote_contains_number: Vec<NumCase>,
    recency_factor: Vec<RecencyCase>,
}

#[derive(Deserialize)]
struct NormCase {
    input: String,
    expected: String,
}

#[derive(Deserialize)]
struct QuoteCase {
    source: String,
    quote: String,
    expected: bool,
}

#[derive(Deserialize)]
struct NumCase {
    quote: String,
    expected_num: f64,
    expected: bool,
}

#[derive(Deserialize)]
struct RecencyCase {
    age_actions: i64,
    age_ms: i64,
    scope: String,
    expected: f64,
}

#[test]
fn conformance_grounding_and_decay_matches_liquid_core() {
    let raw = include_str!("../conformance/liquid_core_fixtures.json");
    let fixtures: Fixtures = serde_json::from_str(raw).expect("valid fixture json");

    for c in &fixtures.normalize_dimension_key {
        assert_eq!(
            normalize_dimension_key(&c.input),
            c.expected,
            "normalize_dimension_key({:?})",
            c.input
        );
    }

    for c in &fixtures.verify_quote {
        assert_eq!(
            verify_quote(&c.source, &c.quote),
            c.expected,
            "verify_quote({:?}, {:?})",
            c.source,
            c.quote
        );
    }

    for c in &fixtures.quote_contains_number {
        assert_eq!(
            quote_contains_number(&c.quote, c.expected_num),
            c.expected,
            "quote_contains_number({:?}, {})",
            c.quote,
            c.expected_num
        );
    }

    let lc_decay = TasteDecayConfig::liquid_core_defaults();
    for c in &fixtures.recency_factor {
        let got = compute_recency_factor(
            c.age_actions,
            c.age_ms,
            PreferenceScope::parse(&c.scope),
            &lc_decay,
        );
        assert!(
            (got - c.expected).abs() < 1e-6,
            "recency_factor({}, {}, {}) = {}, expected {}",
            c.age_actions,
            c.age_ms,
            c.scope,
            got,
            c.expected
        );
    }
}

#[test]
fn grounded_preference_ignores_confidence_and_rejects_hallucinations() {
    let source = "Keep the API stateless for this repo, no session cookies.";
    let ok = validate_grounded_preference(
        source,
        &serde_json::json!({
            "dim": "  Stateless API ",
            "polarity": "want",
            "strength": "must",
            "scope": "context",
            "quote": "Keep the API stateless",
            "confidence": 0.99
        }),
    );
    let pref = ok.expect("should accept verbatim quote");
    assert_eq!(pref.dim, "stateless_api");
    assert_eq!(pref.polarity, PreferencePolarity::Want);
    assert_eq!(pref.strength, PreferenceStrength::Must);
    assert_eq!(pref.scope, Some(PreferenceScope::Context));

    let bad = validate_grounded_preference(
        source,
        &serde_json::json!({
            "dim": "graphql",
            "polarity": "want",
            "strength": "must",
            "quote": "always use graphql",
            "confidence": 1.0
        }),
    );
    assert!(bad.is_none(), "hallucinated quote must be rejected");
}

#[test]
fn scope_precedence_superseding_and_lifo_restore() {
    let db = Database::open_in_memory().unwrap();
    let decay = TasteDecayConfig::liquid_core_defaults();

    // User-wide must rule
    let user_rule = db
        .upsert_taste_rule(
            &TasteUpsertInput {
                dim_key: "unit_tests".into(),
                label: Some("Unit tests".into()),
                kind: DimensionKind::Bool,
                origin: DimensionOrigin::Discovered,
                status: Some(DimensionStatus::Live),
                scope: PreferenceScope::User,
                context_id: None,
                polarity: PreferencePolarity::Want,
                strength: Some(PreferenceStrength::Must),
                rule_summary: "Always add unit tests without asking".into(),
                weight: None,
                quote: Some("always add unit tests".into()),
                supersede: false,
                source_decision_id: None,
            },
            &decay,
            "human",
        )
        .unwrap();
    assert_eq!(user_rule.status, DimensionStatus::Live);

    // Session mute overrides user rule without deleting it
    let session_mute = db
        .upsert_taste_rule(
            &TasteUpsertInput {
                dim_key: "unit_tests".into(),
                label: None,
                kind: DimensionKind::Bool,
                origin: DimensionOrigin::Discovered,
                status: None,
                scope: PreferenceScope::Session,
                context_id: Some("sess_1".into()),
                polarity: PreferencePolarity::Indifferent,
                strength: None,
                rule_summary: "Skip tests for quick prototype".into(),
                weight: None,
                quote: Some("skip tests right now".into()),
                supersede: true,
                source_decision_id: None,
            },
            &decay,
            "human",
        )
        .unwrap();

    let all = db.list_taste_rules(false).unwrap();
    let seq = db.action_seq().unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();

    // In sess_1, session mute suppresses user rule
    let resolved_s1 = resolve_effective_rules(&all, Some("ABR"), Some("sess_1"), seq, now_ms, &decay, true);
    assert!(resolved_s1.is_empty(), "session mute should suppress user rule");

    // In sess_2, user rule still applies
    let resolved_s2 = resolve_effective_rules(&all, Some("ABR"), Some("sess_2"), seq, now_ms, &decay, true);
    assert_eq!(resolved_s2.len(), 1);
    assert_eq!(resolved_s2[0].rule.id, user_rule.id);

    // Restoring history-free session mute drops it and re-exposes user rule in sess_1
    let restored = db.restore_taste_rule(&session_mute.id, "human").unwrap();
    assert!(restored.is_none());
    let all2 = db.list_taste_rules(false).unwrap();
    let resolved_s1_after =
        resolve_effective_rules(&all2, Some("ABR"), Some("sess_1"), seq + 1, now_ms, &decay, true);
    assert_eq!(resolved_s1_after.len(), 1);

    // Contradicting user rule in same scope snapshots prior revision and allows LIFO restore
    let flipped = db
        .upsert_taste_rule(
            &TasteUpsertInput {
                dim_key: "unit_tests".into(),
                label: None,
                kind: DimensionKind::Bool,
                origin: DimensionOrigin::Discovered,
                status: Some(DimensionStatus::Live),
                scope: PreferenceScope::User,
                context_id: None,
                polarity: PreferencePolarity::Avoid,
                strength: Some(PreferenceStrength::Must),
                rule_summary: "Do not add unit tests automatically".into(),
                weight: None,
                quote: Some("stop adding unit tests".into()),
                supersede: false,
                source_decision_id: None,
            },
            &decay,
            "human",
        )
        .unwrap();
    assert_eq!(flipped.polarity, PreferencePolarity::Avoid);
    assert_eq!(flipped.revision, 2);
    assert_eq!(flipped.superseded_history.len(), 1);

    let undone = db.restore_taste_rule(&flipped.id, "human").unwrap().unwrap();
    assert_eq!(undone.polarity, PreferencePolarity::Want);
    assert_eq!(undone.revision, 3);
    assert!(undone.superseded_history.is_empty());
}
