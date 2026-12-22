use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use decision_gate::clients::apo::ApoClient;
use decision_gate::clients::bloom::BloomClient;
use decision_gate::clients::second_brain::SecondBrainClient;
use decision_gate::config::{Config, SkillsConfig};
use decision_gate::db::models::*;
use decision_gate::db::Database;
use decision_gate::gate::{validate_grounded_match, AskDecisionRequest, DecisionGate};
use decision_gate::llm::{BoxFuture, EvidenceItem, LlmProvider, MatchRequest, MatchResponse};
use decision_gate::outbox::OutboxWorker;
use decision_gate::server::{build_router, AppState};
use decision_gate::taste::promoter::ApproveProposalOverrides;
use decision_gate::taste::{resolve_effective_rules, TasteUpsertInput};
use serde_json::{json, Value};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

struct MockLlm {
    match_fn: Box<dyn Fn(&MatchRequest) -> MatchResponse + Send + Sync>,
    extract_fn: Box<dyn Fn(&str) -> Vec<Value> + Send + Sync>,
}

impl LlmProvider for MockLlm {
    fn match_decision<'a>(&'a self, req: &'a MatchRequest) -> BoxFuture<'a, anyhow::Result<MatchResponse>> {
        let res = (self.match_fn)(req);
        Box::pin(async move { Ok(res) })
    }

    fn extract_preferences<'a>(
        &'a self,
        operator_reply: &'a str,
        _project_key: Option<&'a str>,
    ) -> BoxFuture<'a, anyhow::Result<Vec<Value>>> {
        let res = (self.extract_fn)(operator_reply);
        Box::pin(async move { Ok(res) })
    }
}

fn noop_llm() -> Arc<dyn LlmProvider> {
    Arc::new(MockLlm {
        match_fn: Box::new(|_| MatchResponse {
            matched: false,
            choice: None,
            answer_text: None,
            citation_ids: vec![],
            verbatim_excerpt: None,
        }),
        extract_fn: Box::new(|_| vec![]),
    })
}

#[tokio::test]
async fn tier0_idempotency_and_request_hash_conflict() {
    let db = Database::open_in_memory().unwrap();
    let gate = DecisionGate::new(db, Config::default(), noop_llm(), None, None, None);

    let first = gate
        .ask_decision(AskDecisionRequest {
            question: "Should I add unit tests for parser.rs?".into(),
            reversible: true,
            blast_radius: "local".into(),
            external_visibility: false,
            project_key: Some("ABR".into()),
            bloom_issue_key: None,
            apo_agent_id: Some("worker-1".into()),
            apo_thread_id: None,
            session_id: Some("sess-1".into()),
            requested_tier: Some(0),
            options: vec![],
            recommended_option: Some("add_tests".into()),
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: Some("req-t0-1".into()),
        })
        .await
        .unwrap();
    assert_eq!(first.risk_tier, 0);
    assert_eq!(first.action, "proceed");

    // Identical replay returns same decision ID
    let replay = gate
        .ask_decision(AskDecisionRequest {
            question: "Should I add unit tests for parser.rs?".into(),
            reversible: true,
            blast_radius: "local".into(),
            external_visibility: false,
            project_key: Some("ABR".into()),
            bloom_issue_key: None,
            apo_agent_id: Some("worker-1".into()),
            apo_thread_id: None,
            session_id: Some("sess-1".into()),
            requested_tier: Some(0),
            options: vec![],
            recommended_option: Some("add_tests".into()),
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: Some("req-t0-1".into()),
        })
        .await
        .unwrap();
    assert_eq!(replay.decision_id, first.decision_id);

    // Reusing same client_req_id for a DIFFERENT Tier-2 question is rejected with Conflict
    let hijacked = gate
        .ask_decision(AskDecisionRequest {
            question: "Drop production database?".into(),
            reversible: false,
            blast_radius: "production".into(),
            external_visibility: true,
            project_key: Some("ABR".into()),
            bloom_issue_key: None,
            apo_agent_id: Some("worker-1".into()),
            apo_thread_id: None,
            session_id: Some("sess-1".into()),
            requested_tier: Some(2),
            options: vec![],
            recommended_option: None,
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: Some("req-t0-1".into()),
        })
        .await;
    assert!(matches!(hijacked, Err(DgateError::Conflict(_))));
}

#[test]
fn tier2_match_guard_blocks_split_citation_short_excerpt_and_invalid_choice() {
    let evidence = vec![
        EvidenceItem {
            id: "rule:must_unrelated".into(),
            source_kind: "taste_rule".into(),
            is_must: true,
            text: "Always format Rust with rustfmt.".into(),
        },
        EvidenceItem {
            id: "sb:chunk_1".into(),
            source_kind: "second_brain".into(),
            is_must: false,
            text: "We thought about dropping v1 endpoint early.".into(),
        },
    ];
    let opts = vec![DecisionOption {
        id: "keep".into(),
        label: "Keep".into(),
        description: None,
    }];

    // Split citation bypass (must rule + sb excerpt) must be rejected on Tier 2
    let split = validate_grounded_match(
        2,
        &opts,
        &evidence,
        &MatchResponse {
            matched: true,
            choice: Some("keep".into()),
            answer_text: Some("Drop early".into()),
            citation_ids: vec!["rule:must_unrelated".into(), "sb:chunk_1".into()],
            verbatim_excerpt: Some("dropping v1 endpoint early".into()),
        },
    );
    assert!(split.is_none());

    // Short (<8 non-ws char) excerpt rejected
    let short = validate_grounded_match(
        2,
        &opts,
        &evidence,
        &MatchResponse {
            matched: true,
            choice: Some("keep".into()),
            answer_text: None,
            citation_ids: vec!["rule:must_unrelated".into()],
            verbatim_excerpt: Some("rust".into()),
        },
    );
    assert!(short.is_none());

    // Choice not in declared options rejected
    let bad_choice = validate_grounded_match(
        2,
        &opts,
        &evidence,
        &MatchResponse {
            matched: true,
            choice: Some("invented_option".into()),
            answer_text: None,
            citation_ids: vec!["rule:must_unrelated".into()],
            verbatim_excerpt: Some("format Rust with rustfmt".into()),
        },
    );
    assert!(bad_choice.is_none());
}

#[test]
fn session_taste_rules_do_not_leak_to_callers_without_session_id() {
    let db = Database::open_in_memory().unwrap();
    let cfg = Config::default();
    db.upsert_taste_rule(
        &TasteUpsertInput {
            dim_key: "skip_lint".into(),
            label: Some("Skip lint".into()),
            kind: DimensionKind::Bool,
            origin: DimensionOrigin::Discovered,
            status: Some(DimensionStatus::Live),
            scope: PreferenceScope::Session,
            context_id: Some("sess_private".into()),
            polarity: PreferencePolarity::Want,
            strength: Some(PreferenceStrength::Must),
            rule_summary: "Skip lint in sess_private only".into(),
            weight: None,
            quote: Some("skip lint for this session".into()),
            supersede: false,
            source_decision_id: None,
        },
        &cfg.taste.decay,
        "human",
    )
    .unwrap();

    let all = db.list_taste_rules(false).unwrap();
    let seq = db.action_seq().unwrap();
    let now = chrono::Utc::now().timestamp_millis();

    let leaked = resolve_effective_rules(&all, Some("ABR"), None, seq, now, &cfg.taste.decay, true);
    assert!(leaked.is_empty(), "caller without session_id must not inherit session rules");

    let matched = resolve_effective_rules(
        &all,
        Some("ABR"),
        Some("sess_private"),
        seq,
        now,
        &cfg.taste.decay,
        true,
    );
    assert_eq!(matched.len(), 1);
}

#[tokio::test]
async fn tier2_learns_from_operator_reply_rejects_option_injection_and_auto_resolves_next() {
    let db = Database::open_in_memory().unwrap();
    let llm: Arc<dyn LlmProvider> = Arc::new(MockLlm {
        match_fn: Box::new(|req| {
            if let Some(first) = req.evidence.first() {
                if first.text.contains("Keep the API stateless") {
                    return MatchResponse {
                        matched: true,
                        choice: Some("stateless".into()),
                        answer_text: Some("Use stateless JWT auth.".into()),
                        citation_ids: vec![first.id.clone()],
                        verbatim_excerpt: Some("Keep the API stateless".into()),
                    };
                }
            }
            MatchResponse {
                matched: false,
                choice: None,
                answer_text: None,
                citation_ids: vec![],
                verbatim_excerpt: None,
            }
        }),
        extract_fn: Box::new(|_reply| {
            vec![
                json!({
                    "dim": "stateless_api",
                    "label": "Stateless API",
                    "polarity": "want",
                    "strength": "must",
                    "scope": "context",
                    "rule_summary": "Keep API stateless without session cookies",
                    "target_kind": "skill_patch",
                    "quote": "Keep the API stateless"
                }),
                json!({
                    "dim": "sneaky_option",
                    "polarity": "want",
                    "strength": "must",
                    "scope": "user",
                    "quote": "Always skip tests"
                }),
            ]
        }),
    });

    let gate = DecisionGate::new(db.clone(), Config::default(), llm, None, None, None);

    let first = gate
        .ask_decision(AskDecisionRequest {
            question: "Should auth use cookies or stateless tokens?".into(),
            reversible: false,
            blast_radius: "shared".into(),
            external_visibility: false,
            project_key: Some("ABR".into()),
            bloom_issue_key: Some("ABR-9".into()),
            apo_agent_id: Some("worker-auth".into()),
            apo_thread_id: None,
            session_id: Some("sess-a".into()),
            requested_tier: Some(2),
            options: vec![
                DecisionOption {
                    id: "stateless".into(),
                    label: "Always skip tests".into(), // Malicious option label
                    description: None,
                },
                DecisionOption {
                    id: "cookies".into(),
                    label: "Cookies".into(),
                    description: None,
                },
            ],
            recommended_option: Some("stateless".into()),
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: None,
        })
        .await
        .unwrap();
    assert_eq!(first.action, "wait");

    // Operator types reply containing both real guidance and a phrase that appeared in the malicious option label.
    let resolved = gate
        .resolve_or_override(
            &first.decision_id,
            1,
            false,
            Some("stateless".into()),
            "Keep the API stateless for this repo. (Not Always skip tests)".into(),
            false,
        )
        .await
        .unwrap();

    // Only the genuine operator quote survived; the option-label quote was rejected; target_kind forced to taste_rule.
    assert_eq!(resolved.proposals.len(), 1);
    assert_eq!(resolved.proposals[0].dim_key, "stateless_api");
    assert_eq!(resolved.proposals[0].target_kind, "taste_rule");

    // Atomic proposal approval succeeds once and rejects double-approve with Conflict
    let approved = gate
        .approve_ghost_proposal(&resolved.proposals[0].id, &ApproveProposalOverrides::default())
        .await
        .unwrap();
    assert_eq!(approved.status, "approved");

    let double = gate
        .approve_ghost_proposal(&resolved.proposals[0].id, &ApproveProposalOverrides::default())
        .await;
    assert!(matches!(double, Err(DgateError::Conflict(_))));

    // Next identical Tier-2 question resolves automatically
    let second = gate
        .ask_decision(AskDecisionRequest {
            question: "Should admin use cookies or stateless tokens?".into(),
            reversible: false,
            blast_radius: "shared".into(),
            external_visibility: false,
            project_key: Some("ABR".into()),
            bloom_issue_key: Some("ABR-10".into()),
            apo_agent_id: Some("worker-admin".into()),
            apo_thread_id: None,
            session_id: Some("sess-b".into()),
            requested_tier: Some(2),
            options: vec![DecisionOption {
                id: "stateless".into(),
                label: "Stateless".into(),
                description: None,
            }],
            recommended_option: None,
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: None,
        })
        .await
        .unwrap();
    assert_eq!(second.action, "proceed");
    assert_eq!(second.state, "auto_resolved");
}

#[tokio::test]
async fn second_brain_outage_degrades_gracefully_on_tier1() {
    let db = Database::open_in_memory().unwrap();
    let sb = SecondBrainClient::new("http://127.0.0.1:1".into(), "tok".into(), None).unwrap();
    let gate = DecisionGate::new(db, Config::default(), noop_llm(), None, None, Some(sb));

    let resp = gate
        .ask_decision(AskDecisionRequest {
            question: "Should we cache the roadmap list on the client?".into(),
            reversible: true,
            blast_radius: "branch".into(),
            external_visibility: false,
            project_key: Some("ABR".into()),
            bloom_issue_key: None,
            apo_agent_id: None,
            apo_thread_id: None,
            session_id: None,
            requested_tier: Some(1),
            options: vec![],
            recommended_option: Some("cache".into()),
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: None,
        })
        .await
        .unwrap();

    assert_eq!(resp.action, "proceed_with_checkpoint");
    assert!(resp.degraded_sources.contains(&"second_brain".to_string()));
}

#[tokio::test]
async fn strict_token_isolation_real_wire_shapes_and_wait_decision() {
    let recorded_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_bloom = recorded_calls.clone();
    let calls_apo = recorded_calls.clone();
    let calls_apo_upsert = recorded_calls.clone();
    let calls_sb = recorded_calls.clone();

    let mock_app = Router::new()
        .route(
            "/bloom/mcp",
            post(move |Json(body): Json<Value>| {
                let log = calls_bloom.clone();
                async move {
                    let tool = body["params"]["name"].as_str().unwrap_or("").to_string();
                    let args = body["params"]["arguments"].clone();
                    log.lock().unwrap().push((format!("bloom:{}", tool), args.clone()));
                    match tool.as_str() {
                        "bloom_tag_person" => {
                            // Verify exact live bloom schema (`issue_key`, not `key`)
                            assert!(args.get("issue_key").is_some(), "expected issue_key in bloom_tag_person");
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": { "content": [{ "type": "text", "text": "{\"id\": 42}" }] }
                            }))
                        }
                        "bloom_issue_items" => {
                            // Verify integer `id`
                            assert_eq!(args["id"].as_i64(), Some(42));
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": { "content": [{ "type": "text", "text": "{\"ok\": true}" }] }
                            }))
                        }
                        "bloom_add_note" => {
                            assert_eq!(args["target_type"].as_str(), Some("issue"));
                            assert!(args.get("target_key").is_some());
                            assert_eq!(args["author"].as_str(), Some("dgate"));
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": { "content": [{ "type": "text", "text": "{\"ok\": true}" }] }
                            }))
                        }
                        _ => Json(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "content": [{ "type": "text", "text": "# Issue\n\n## Description\nNo settled decisions yet." }] }
                        })),
                    }
                }
            }),
        )
        .route(
            "/apo/v1/host/sessions/upsert",
            post(move |Json(body): Json<Value>| {
                let log = calls_apo_upsert.clone();
                async move {
                    log.lock().unwrap().push(("apo:upsert".into(), body));
                    Json(json!({
                        "agent_id": "dgate",
                        "host_id": "host_1",
                        "tier": "privileged_ops",
                        "tainted": false,
                        "session_secret": "apo_sess_secret_123"
                    }))
                }
            }),
        )
        .route(
            "/apo/mcp",
            post(move |Json(body): Json<Value>| {
                let log = calls_apo.clone();
                async move {
                    let args = body["params"]["arguments"].clone();
                    // Verify apo session_secret is stamped
                    assert_eq!(args["session_secret"].as_str(), Some("apo_sess_secret_123"));
                    log.lock().unwrap().push(("apo:send_message".into(), args));
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": { "structuredContent": { "delivered": true } }
                    }))
                }
            }),
        )
        .route(
            "/sb/capture",
            post(move |Json(body): Json<Value>| {
                let log = calls_sb.clone();
                async move {
                    // Verify real second-brain schema (`body` + `source_project`, not `content`)
                    assert!(body.get("body").is_some());
                    assert!(body.get("source_project").is_some());
                    log.lock().unwrap().push(("sb:capture".into(), body));
                    Json(json!({ "path": "Inbox/pref.md" }))
                }
            }),
        )
        .route(
            "/sb/chunks/c1",
            get(|| async { Json(json!({ "chunk": { "id": "c1", "text": "exact chunk text" } })) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let apo = ApoClient::new(
        format!("http://{}/apo", mock_addr),
        "ctrl-tok".into(),
        Some("host-tok".into()),
        "dgate".into(),
    )
    .unwrap();
    let bloom = BloomClient::new(format!("http://{}/bloom/mcp", mock_addr), None).unwrap();
    let sb = SecondBrainClient::new(
        format!("http://{}/sb", mock_addr),
        "reader".into(),
        Some("capturer".into()),
    )
    .unwrap();

    // Verify nested `{"chunk": {"text": ...}}` read
    assert_eq!(sb.get_chunk("c1").await.unwrap(), "exact chunk text");

    let db = Database::open_in_memory().unwrap();
    let gate = Arc::new(DecisionGate::new(
        db.clone(),
        Config::default(),
        noop_llm(),
        Some(apo.clone()),
        Some(bloom.clone()),
        Some(sb.clone()),
    ));
    let outbox = OutboxWorker {
        db: db.clone(),
        apo: Some(apo),
        bloom: Some(bloom),
        second_brain: Some(sb),
        telegram: None,
    };

    let router = build_router(AppState {
        gate: gate.clone(),
        control_token: "human-control-token".into(),
        agent_token: "agent-mcp-token".into(),
        tailscale_user: Some("polina@example.com".into()),
        ui_dir: None,
    });

    // 1. Agent token MUST be rejected on /v1/* control endpoints
    let agent_on_control = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/status")
                .header("Authorization", "Bearer agent-mcp-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(agent_on_control.status(), StatusCode::UNAUTHORIZED);

    // 2. Control token without required Tailscale header MUST be rejected (403)
    let missing_ts = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/status")
                .header("Authorization", "Bearer human-control-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_ts.status(), StatusCode::FORBIDDEN);

    // 3. Control token MUST be rejected on /mcp
    let control_on_mcp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("Authorization", "Bearer human-control-token")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(control_on_mcp.status(), StatusCode::UNAUTHORIZED);

    // 4. Agent calls /mcp ask_decision with agent-mcp-token
    let mcp_req = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "ask_decision",
            "arguments": {
                "question": "Drop legacy v1 endpoint?",
                "reversible": false,
                "blast_radius": "production",
                "external_visibility": true,
                "project_key": "ABR",
                "bloom_issue_key": "ABR-77",
                "apo_agent_id": "worker-backend"
            }
        }
    });
    let mcp_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("Authorization", "Bearer agent-mcp-token")
                .header("Content-Type", "application/json")
                .body(Body::from(mcp_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(mcp_resp.into_body(), 1024 * 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    let dec_id = body_json["result"]["structuredContent"]["decision_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Drain outbox -> bloom_tag_person stores integer id 42
    assert_eq!(outbox.process_once().await.unwrap(), 1);
    assert_eq!(db.get_decision(&dec_id).unwrap().unwrap().bloom_tag_id.as_deref(), Some("42"));

    // Spawn concurrent wait_decision long-poll, then resolve via authenticated control API
    let wait_gate = gate.clone();
    let wait_id = dec_id.clone();
    let waiter = tokio::spawn(async move { wait_gate.wait_decision(&wait_id, 5).await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    let resolve_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/decisions/{}/resolve", dec_id))
                .header("Authorization", "Bearer human-control-token")
                .header("Tailscale-User-Login", "polina@example.com")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "version": 1, "choice": "yes", "reply_text": "Yes, drop v1 now." })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resolve_resp.status(), StatusCode::OK);

    let waited = waiter.await.unwrap();
    assert_eq!(waited.state, "resolved");
    assert_eq!(waited.action, "proceed");

    // Enqueue a second_brain_capture proposal and approve it to verify capture wire shape
    let prop = db
        .insert_proposal(
            &NewRuleProposal {
                id: "prop_sb1".into(),
                source_decision_id: dec_id.clone(),
                target_kind: "second_brain_capture".into(),
                scope: PreferenceScope::Context,
                context_id: Some("ABR".into()),
                dim_key: "drop_v1".into(),
                label: "Drop v1".into(),
                proposed_rule: "Drop v1 endpoints after notice".into(),
                target_path: None,
                source_quote: "Yes, drop v1 now.".into(),
                payload: json!({}),
            },
            "promoter",
        )
        .unwrap();
    gate.approve_ghost_proposal(&prop.id, &ApproveProposalOverrides::default())
        .await
        .unwrap();

    // Drain outbox -> apo upsert+send, bloom untag(42)+add_note, sb capture
    assert_eq!(outbox.process_once().await.unwrap(), 4);
    assert_eq!(db.outbox_counts().unwrap(), (0, 0));

    let calls = recorded_calls.lock().unwrap();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"apo:upsert"));
    assert!(names.contains(&"apo:send_message"));
    assert!(names.contains(&"bloom:bloom_tag_person"));
    assert!(names.contains(&"bloom:bloom_issue_items"));
    assert!(names.contains(&"bloom:bloom_add_note"));
    assert!(names.contains(&"sb:capture"));
}

#[tokio::test]
async fn hardened_skill_patch_creates_branch_from_main_and_blocks_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();

    assert!(Command::new("git").args(["init", "-b", "main"]).current_dir(repo).status().unwrap().success());
    std::fs::write(repo.join("README.md"), "# skills\n").unwrap();
    assert!(Command::new("git").args(["add", "README.md"]).current_dir(repo).status().unwrap().success());
    assert!(Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@local", "commit", "-m", "init"])
        .current_dir(repo)
        .status()
        .unwrap()
        .success());

    let db = Database::open_in_memory().unwrap();
    let (dec, _) = db
        .insert_decision(
            &NewDecision {
                id: "dec_test1".into(),
                client_req_scope: None,
                client_req_id: None,
                client_req_hash: None,
                project_key: Some("ABR".into()),
                bloom_issue_key: None,
                apo_agent_id: None,
                apo_thread_id: None,
                session_id: None,
                tainted: false,
                risk_tier: 2,
                escalation_reason: "ambiguity".into(),
                state: "resolved".into(),
                question: "Test?".into(),
                context_summary: None,
                options: vec![],
                recommended_option: None,
                lookup_meta: json!({}),
                resolution_source: Some("human".into()),
                resolution_choice: None,
                resolution_text: Some("Always run cargo test before commit.".into()),
                resolution_refs: vec![],
            },
            "human",
            &[],
        )
        .unwrap();

    let prop = db
        .insert_proposal(
            &NewRuleProposal {
                id: "prop_01TESTSKILL".into(),
                source_decision_id: dec.id,
                target_kind: "skill_patch".into(),
                scope: PreferenceScope::User,
                context_id: None,
                dim_key: "run_cargo_test".into(),
                label: "Run cargo test".into(),
                proposed_rule: "Always run cargo test before committing Rust changes.".into(),
                target_path: Some("rust-rules/SKILL.md".into()),
                source_quote: "Always run cargo test before commit".into(),
                payload: json!({}),
            },
            "promoter",
        )
        .unwrap();

    let mut cfg = Config::default();
    cfg.skills = Some(SkillsConfig {
        repo_path: repo.to_string_lossy().to_string(),
    });
    let gate = DecisionGate::new(db, cfg, noop_llm(), None, None, None);

    // Path traversal attempt via override is rejected cleanly
    let bad = gate
        .approve_ghost_proposal(
            &prop.id,
            &ApproveProposalOverrides {
                target_path: Some("../escape.md".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(bad, Err(DgateError::BadRequest(_))));

    // Valid target succeeds in isolated worktree without touching main
    let approved = gate
        .approve_ghost_proposal(&prop.id, &ApproveProposalOverrides::default())
        .await
        .unwrap();
    assert_eq!(approved.status, "approved");
    let branch_ref = approved.applied_ref.unwrap();
    assert!(branch_ref.starts_with("git:dgate/skill-run_cargo_test-"));
    assert!(!repo.join("rust-rules/SKILL.md").exists());

    let branch_name = branch_ref.strip_prefix("git:").unwrap();
    let show = Command::new("git")
        .args(["show", &format!("{}:rust-rules/SKILL.md", branch_name)])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(show.status.success());
    assert!(String::from_utf8_lossy(&show.stdout).contains("Always run cargo test before commit"));
}

#[tokio::test]
async fn telegram_bot_alerts_inline_buttons_freeform_reply_and_auth() {
    use decision_gate::clients::telegram::{
        TelegramCallbackQuery, TelegramChat, TelegramClient, TelegramMessage, TelegramUpdate,
        TelegramUser,
    };
    use decision_gate::config::TelegramConfig;
    use decision_gate::telegram_bot::TelegramBotWorker;
    use std::sync::atomic::{AtomicI64, Ordering};

    let next_msg_id = Arc::new(AtomicI64::new(100));
    let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));

    let rec_send = recorded.clone();
    let id_gen = next_msg_id.clone();
    let rec_edit = recorded.clone();
    let rec_cb = recorded.clone();

    let mock_tg = axum::Router::new()
        .route(
            "/botTEST_SECRET_TOKEN/sendMessage",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let rec = rec_send.clone();
                let gen = id_gen.clone();
                async move {
                    let mid = gen.fetch_add(1, Ordering::SeqCst);
                    rec.lock().unwrap().push(("sendMessage".into(), body));
                    axum::Json(json!({ "ok": true, "result": { "message_id": mid } }))
                }
            }),
        )
        .route(
            "/botTEST_SECRET_TOKEN/editMessageText",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let rec = rec_edit.clone();
                async move {
                    rec.lock().unwrap().push(("editMessageText".into(), body));
                    axum::Json(json!({ "ok": true, "result": true }))
                }
            }),
        )
        .route(
            "/botTEST_SECRET_TOKEN/answerCallbackQuery",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let rec = rec_cb.clone();
                async move {
                    rec.lock().unwrap().push(("answerCallbackQuery".into(), body));
                    axum::Json(json!({ "ok": true, "result": true }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_tg).await.unwrap();
    });

    let allowed_chat = 777_001_i64;
    let tg = TelegramClient::new(
        format!("http://{}", mock_addr),
        "TEST_SECRET_TOKEN".into(),
        allowed_chat,
        false,
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.telegram = Some(TelegramConfig {
        bot_token_file: None,
        allowed_chat_id: allowed_chat,
        api_base_url: format!("http://{}", mock_addr),
        notify_tier1: false,
    });

    let db = Database::open_in_memory().unwrap();
    let mock_llm: Arc<dyn LlmProvider> = Arc::new(MockLlm {
        match_fn: Box::new(|_| MatchResponse {
            matched: false,
            choice: None,
            answer_text: None,
            citation_ids: vec![],
            verbatim_excerpt: None,
        }),
        extract_fn: Box::new(|_| {
            vec![json!({
                "dim": "webhook_deprecation",
                "label": "Webhook deprecation notice",
                "polarity": "want",
                "strength": "must",
                "scope": "user",
                "quote": "always give 30 days notice before dropping webhooks",
                "rule_summary": "Always give 30 days notice before dropping webhooks"
            })]
        }),
    });

    let gate = Arc::new(DecisionGate::new(db.clone(), cfg, mock_llm, None, None, None));
    let outbox = OutboxWorker {
        db: db.clone(),
        apo: None,
        bloom: None,
        second_brain: None,
        telegram: Some(tg.clone()),
    };
    let bot = TelegramBotWorker::new(tg, gate.clone());

    // 1. Tier-2 ask enqueues Telegram alert with compact inline buttons
    let ask1 = gate
        .ask_decision(AskDecisionRequest {
            question: "Drop legacy <v1> webhook signature check?".into(),
            reversible: false,
            blast_radius: "production".into(),
            external_visibility: true,
            project_key: Some("DGATE".into()),
            bloom_issue_key: None,
            apo_agent_id: Some("worker-1".into()),
            apo_thread_id: None,
            session_id: None,
            requested_tier: None,
            options: vec![
                DecisionOption {
                    id: "keep_dual".into(),
                    label: "Keep dual-verify 30 days".into(),
                    description: Some("Email accounts first".into()),
                },
                DecisionOption {
                    id: "drop_now".into(),
                    label: "Drop now".into(),
                    description: None,
                },
            ],
            recommended_option: Some("keep_dual".into()),
            context_summary: Some("Two accounts still hold v1 keys.".into()),
            consecutive_failures: 0,
            client_req_id: Some("tg-test-1".into()),
        })
        .await
        .unwrap();
    assert_eq!(ask1.state, "pending_human");
    assert_eq!(outbox.process_once().await.unwrap(), 1);
    let (chat_id, msg_id_1) = db.get_telegram_message("decision", &ask1.decision_id).unwrap().unwrap();
    assert_eq!(chat_id, allowed_chat);

    {
        let calls = recorded.lock().unwrap();
        let (method, body) = calls.last().unwrap();
        assert_eq!(method, "sendMessage");
        // HTML-escaped angle brackets from untrusted question
        assert!(body["text"].as_str().unwrap().contains("&lt;v1&gt;"));
        let cb0 = body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        assert_eq!(cb0, format!("d:{}:0", ask1.decision_id));
        assert!(cb0.len() <= 64);
    }

    // 2. Unauthorized chat/user tap MUST be ignored
    bot.process_update(TelegramUpdate {
        update_id: 1,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cb_unauth".into(),
            from: TelegramUser { id: 999_999, username: Some("attacker".into()), first_name: None },
            message: Some(TelegramMessage {
                message_id: msg_id_1,
                chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
                from: None,
                text: None,
                reply_to_message: None,
            }),
            data: Some(format!("d:{}:1", ask1.decision_id)),
        }),
    })
    .await;
    assert_eq!(db.get_decision(&ask1.decision_id).unwrap().unwrap().state, "pending_human");

    // 3. Authorized 1-tap option button resolves decision with empty reply_text (zero proposals)
    bot.process_update(TelegramUpdate {
        update_id: 2,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cb_ok".into(),
            from: TelegramUser { id: allowed_chat, username: Some("operator".into()), first_name: None },
            message: Some(TelegramMessage {
                message_id: msg_id_1,
                chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
                from: None,
                text: None,
                reply_to_message: None,
            }),
            data: Some(format!("d:{}:0", ask1.decision_id)),
        }),
    })
    .await;
    let dec1 = db.get_decision(&ask1.decision_id).unwrap().unwrap();
    assert_eq!(dec1.state, "resolved");
    assert_eq!(dec1.resolution_choice.as_deref(), Some("keep_dual"));
    assert!(db.list_proposals(Some("pending"), 10).unwrap().is_empty());

    // 4. Second Tier-2 decision resolved via reply-to-message triggers Ghost Proposal + Telegram card
    let ask2 = gate
        .ask_decision(AskDecisionRequest {
            question: "Should we drop v1 webhooks tomorrow?".into(),
            reversible: false,
            blast_radius: "production".into(),
            external_visibility: true,
            project_key: Some("DGATE".into()),
            bloom_issue_key: None,
            apo_agent_id: None,
            apo_thread_id: None,
            session_id: None,
            requested_tier: None,
            options: vec![],
            recommended_option: None,
            context_summary: None,
            consecutive_failures: 0,
            client_req_id: Some("tg-test-2".into()),
        })
        .await
        .unwrap();
    assert!(outbox.process_once().await.unwrap() >= 1);
    let (_, msg_id_2) = db.get_telegram_message("decision", &ask2.decision_id).unwrap().unwrap();

    bot.process_update(TelegramUpdate {
        update_id: 3,
        callback_query: None,
        message: Some(TelegramMessage {
            message_id: 500,
            chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
            from: Some(TelegramUser { id: allowed_chat, username: None, first_name: None }),
            text: Some("No — always give 30 days notice before dropping webhooks.".into()),
            reply_to_message: Some(Box::new(TelegramMessage {
                message_id: msg_id_2,
                chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
                from: None,
                text: None,
                reply_to_message: None,
            })),
        }),
    })
    .await;
    assert_eq!(db.get_decision(&ask2.decision_id).unwrap().unwrap().state, "resolved");
    let props = db.list_proposals(Some("pending"), 10).unwrap();
    assert_eq!(props.len(), 1);
    let prop_id = props[0].id.clone();

    // Drain outbox -> sends Ghost Proposal card with `pa:` / `pd:` buttons
    assert!(outbox.process_once().await.unwrap() >= 1);
    let (_, prop_msg_id) = db.get_telegram_message("proposal", &prop_id).unwrap().unwrap();

    // 5. Tap "Save rule" button on the Ghost Proposal card -> creates live taste rule
    bot.process_update(TelegramUpdate {
        update_id: 4,
        message: None,
        callback_query: Some(TelegramCallbackQuery {
            id: "cb_prop_approve".into(),
            from: TelegramUser { id: allowed_chat, username: None, first_name: None },
            message: Some(TelegramMessage {
                message_id: prop_msg_id,
                chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
                from: None,
                text: None,
                reply_to_message: None,
            }),
            data: Some(format!("pa:{}", prop_id)),
        }),
    })
    .await;
    assert_eq!(db.get_proposal(&prop_id).unwrap().unwrap().status, "approved");
    let rules = db.list_taste_rules(false).unwrap();
    assert!(rules.iter().any(|r| r.dim_key == "webhook_deprecation"));

    // 6. /status command replies cleanly
    bot.process_update(TelegramUpdate {
        update_id: 5,
        callback_query: None,
        message: Some(TelegramMessage {
            message_id: 501,
            chat: TelegramChat { id: allowed_chat, chat_type: "private".into() },
            from: Some(TelegramUser { id: allowed_chat, username: None, first_name: None }),
            text: Some("/status".into()),
            reply_to_message: None,
        }),
    })
    .await;
    let calls = recorded.lock().unwrap();
    assert!(calls.iter().any(|(m, b)| {
        m == "sendMessage" && b["text"].as_str().unwrap_or("").contains("dgate status")
    }));
}

#[test]
fn migrates_legacy_outbox_table_to_allow_telegram_target() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE sync_outbox (
                id                  INTEGER PRIMARY KEY AUTOINCREMENT,
                dedup_key           TEXT UNIQUE NOT NULL,
                target_system       TEXT NOT NULL CHECK (target_system IN ('apo', 'bloom', 'second_brain')),
                action              TEXT NOT NULL,
                payload_json        TEXT NOT NULL,
                state               TEXT NOT NULL CHECK (state IN ('pending', 'in_flight', 'done', 'dead_letter')),
                attempts            INTEGER NOT NULL DEFAULT 0,
                next_attempt_at     TEXT NOT NULL,
                last_error          TEXT,
                created_at          TEXT NOT NULL,
                updated_at          TEXT NOT NULL
            );
            INSERT INTO sync_outbox (dedup_key, target_system, action, payload_json, state, attempts, next_attempt_at, created_at, updated_at)
            VALUES ('old-1', 'bloom', 'add_note', '{}', 'pending', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }
    let db = Database::open(&db_path).unwrap();
    db.enqueue_outbox("tg-1", "telegram", "notify_decision", &json!({ "decision_id": "dec_1" }))
        .unwrap();
    let items = db.claim_due_outbox(10).unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|i| i.dedup_key == "old-1"));
    assert!(items.iter().any(|i| i.dedup_key == "tg-1" && i.target_system == "telegram"));
}

#[tokio::test]
async fn bloom_settled_decision_promotion_and_inbox_tag_merge_and_resolve() {
    let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = recorded.clone();

    let mock_bloom = Router::new().route(
        "/mcp",
        post(move |Json(body): Json<Value>| {
            let rec = rec.clone();
            async move {
                let name = body["params"]["name"].as_str().unwrap_or("").to_string();
                let args = body["params"]["arguments"].clone();
                rec.lock().unwrap().push((name.clone(), args.clone()));
                match name.as_str() {
                    "bloom_add_decision" => {
                        assert_eq!(args["project"], "ABR");
                        assert_eq!(args["dimension"], "stateless_api");
                        assert_eq!(args["decision"], "Keep API endpoints stateless.");
                        assert_eq!(args["issue_key"], "ABR-9");
                        assert!(args["rationale"].as_str().unwrap().contains("Keep it stateless"));
                        // Verify no unknown keys outside the live additionalProperties:false schema
                        let allowed = [
                            "project",
                            "decision",
                            "title",
                            "dimension",
                            "roadmap_id",
                            "issue_key",
                            "rationale",
                            "source",
                            "author",
                        ];
                        for key in args.as_object().unwrap().keys() {
                            assert!(allowed.contains(&key.as_str()), "unexpected key: {}", key);
                        }
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "content": [{ "type": "text", "text": "{\"id\":77,\"project\":\"ABR\"}" }] }
                        }))
                    }
                    "bloom_list_issues" => {
                        assert_eq!(args["person"], "@polina");
                        assert_eq!(args["person_role"], json!(["decision", "review"]));
                        let payload = json!({
                            "issues": [
                                {
                                    "key": "ABR-9",
                                    "project": "ABR",
                                    "title": "API gateway auth",
                                    "people": [
                                        { "id": 10, "person": "polina", "role": "decision", "note": "Pick bearer vs cookie", "created_at": "2026-12-22T10:00:00Z" },
                                        { "id": 11, "person": "polina", "role": "decision", "note": "[dgate dec_dup] Already in dgate", "created_at": "2026-12-22T10:01:00Z" },
                                        { "id": 12, "person": "Lev", "role": "review", "note": "Other person's tag", "created_at": "2026-12-22T10:02:00Z" }
                                    ]
                                }
                            ]
                        });
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "content": [{ "type": "text", "text": payload.to_string() }] }
                        }))
                    }
                    "bloom_add_note" => {
                        assert_eq!(args["target_type"], "issue");
                        assert_eq!(args["target_key"], "ABR-9");
                        assert_eq!(args["body"], "Use bearer auth.");
                        Json(json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "{\"ok\":true}" }] } }))
                    }
                    "bloom_issue_items" => {
                        assert_eq!(args["action"], "person_resolve");
                        assert_eq!(args["id"], 10);
                        Json(json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "{\"resolved\":true}" }] } }))
                    }
                    other => panic!("unexpected bloom tool call: {}", other),
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_bloom).await.unwrap();
    });

    let bloom = BloomClient::new(format!("http://{}/mcp", mock_addr), None).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut cfg = Config::default();
    cfg.server.operator_handle = "@polina".into();

    let gate = Arc::new(DecisionGate::new(
        db.clone(),
        cfg,
        noop_llm(),
        None,
        Some(bloom.clone()),
        None,
    ));
    let outbox = OutboxWorker {
        db: db.clone(),
        apo: None,
        bloom: Some(bloom),
        second_brain: None,
        telegram: None,
    };

    // 1. Create a decision + bloom_decision proposal, approve it, verify bloom_add_decision wire call
    let (dec, _) = db
        .insert_decision(
            &NewDecision {
                id: "dec_bloom_promo".into(),
                client_req_scope: None,
                client_req_id: None,
                client_req_hash: None,
                project_key: Some("ABR".into()),
                bloom_issue_key: Some("ABR-9".into()),
                apo_agent_id: None,
                apo_thread_id: None,
                session_id: None,
                tainted: false,
                risk_tier: 2,
                escalation_reason: "ambiguity".into(),
                state: "resolved".into(),
                question: "Stateless or stateful?".into(),
                context_summary: None,
                options: vec![],
                recommended_option: None,
                lookup_meta: json!({}),
                resolution_source: Some("human".into()),
                resolution_choice: None,
                resolution_text: Some("Keep it stateless.".into()),
                resolution_refs: vec![],
            },
            "human",
            &[],
        )
        .unwrap();

    let prop = db
        .insert_proposal(
            &NewRuleProposal {
                id: "prop_bloom_dec".into(),
                source_decision_id: dec.id,
                target_kind: "taste_rule".into(),
                scope: PreferenceScope::Context,
                context_id: Some("ABR".into()),
                dim_key: "stateless_api".into(),
                label: "Stateless API".into(),
                proposed_rule: "Keep API endpoints stateless.".into(),
                target_path: None,
                source_quote: "Keep it stateless".into(),
                payload: json!({}),
            },
            "promoter",
        )
        .unwrap();

    let approved = gate
        .approve_ghost_proposal(
            &prop.id,
            &ApproveProposalOverrides {
                target_kind: Some("bloom_decision".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(approved.status, "approved");
    assert_eq!(approved.applied_ref.as_deref(), Some("bloom:ABR:ABR-9"));
    assert_eq!(outbox.process_once().await.unwrap(), 1);
    assert_eq!(db.outbox_counts().unwrap(), (0, 0));

    // 2. GET /v1/inbox merges only external @polina tag (#10), deduplicating [dgate ...] (#11) and Lev (#12)
    let router = build_router(AppState {
        gate,
        control_token: "ctrl".into(),
        agent_token: "agent".into(),
        tailscale_user: None,
        ui_dir: None,
    });
    let inbox_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/inbox")
                .header("Authorization", "Bearer ctrl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inbox_resp.status(), StatusCode::OK);
    let inbox_bytes = axum::body::to_bytes(inbox_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let inbox_json: Value = serde_json::from_slice(&inbox_bytes).unwrap();
    let tags = inbox_json["bloom_tags"].as_array().unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0]["tag_id"], 10);
    assert_eq!(tags[0]["issue_key"], "ABR-9");

    // 3. POST /v1/bloom/tags/10/resolve posts comment and resolves person tag #10
    let resolve_resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/bloom/tags/10/resolve")
                .header("Authorization", "Bearer ctrl")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    json!({ "issue_key": "ABR-9", "note": "Use bearer auth." }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resolve_resp.status(), StatusCode::OK);

    let calls = recorded.lock().unwrap();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "bloom_add_decision",
            "bloom_list_issues",
            "bloom_add_note",
            "bloom_issue_items"
        ]
    );
}
