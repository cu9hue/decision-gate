use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use decision_gate::clients::apo::ApoClient;
use decision_gate::clients::bloom::BloomClient;
use decision_gate::clients::second_brain::SecondBrainClient;
use decision_gate::clients::telegram::TelegramClient;
use decision_gate::config::{
    default_config_path, ensure_private_dir, ensure_secret_token, expand_tilde, load_config,
    read_secret_file,
};
use decision_gate::db::models::PreferenceScope;
use decision_gate::db::Database;
use decision_gate::gate::DecisionGate;
use decision_gate::llm::build_llm_provider;
use decision_gate::mcp::run_stdio_proxy;
use decision_gate::outbox::OutboxWorker;
use decision_gate::server::{build_router, AppState};
use decision_gate::telegram_bot::TelegramBotWorker;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "dgate", version, about = "Autonomy gate and decision layer across bloom, apo, and second-brain")]
struct Cli {
    /// Path to config.toml (defaults to ~/.config/dgate/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Output JSON where supported
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize ~/.config/dgate/config.toml and mint separate control.token and agent.token
    Init {
        #[arg(long, default_value = "@operator")]
        operator: String,
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: String,
    },
    /// Run the Decision Gate HTTP + SSE + MCP server and outbox worker
    Serve {
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        ui_dir: Option<PathBuf>,
    },
    /// Seed sample decisions, checkpoints, proposals, and taste rules for local UI testing
    SeedSample,
    /// Run stateless stdio MCP proxy forwarding to `dgate serve` using agent.token
    Mcp {
        #[arg(long)]
        hub: Option<String>,
    },
    /// Show pending human decisions, checkpoints, and Ghost Proposals
    Inbox {
        #[arg(long)]
        project: Option<String>,
    },
    /// Resolve a pending decision card from the terminal
    Reply {
        decision_id: String,
        #[arg(long)]
        version: i64,
        #[arg(long)]
        choice: Option<String>,
        #[arg(long)]
        text: String,
    },
    /// List pending Ghost Proposals
    Proposals,
    /// Approve a pending Ghost Proposal
    Approve {
        proposal_id: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        target: Option<String>,
    },
    /// Dismiss a pending Ghost Proposal
    Dismiss {
        proposal_id: String,
    },
    /// List active resolved taste rules
    Taste {
        #[arg(long)]
        project: Option<String>,
    },
    /// Undo (LIFO restore) a superseded taste rule
    UndoTaste {
        rule_id: String,
    },
    /// Requeue dead-lettered outbox items for retry
    RequeueOutbox,
    /// Check local config, database, and upstream connectivity
    Doctor,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let cfg_path = cli.config.clone();

    match cli.command {
        Commands::Init { operator, bind } => {
            let path = cfg_path.unwrap_or_else(default_config_path);
            if let Some(parent) = path.parent() {
                ensure_private_dir(parent)?;
            }
            if !path.exists() {
                let template = format!(
                    r#"[server]
bind = "{bind}"
db_path = "~/.config/dgate/dgate.db"
control_token_file = "~/.config/dgate/control.token"
agent_token_file = "~/.config/dgate/agent.token"
operator_handle = "{operator}"
hub_url = "http://{bind}"

[policy]
max_stuck_retries = 3
lookup_deadline_ms = 2500
"#
                );
                std::fs::write(&path, template)?;
            }
            let cfg = load_config(Some(&path))?;
            let _control = ensure_secret_token(&cfg.server.control_token_file)?;
            let _agent = ensure_secret_token(&cfg.server.agent_token_file)?;
            let db_path = expand_tilde(&cfg.server.db_path);
            let _db = Database::open(&db_path)?;
            println!(
                "Initialized dgate:\n  config: {}\n  db: {}\n  control_token: {}\n  agent_token: {}",
                path.display(),
                db_path.display(),
                expand_tilde(&cfg.server.control_token_file).display(),
                expand_tilde(&cfg.server.agent_token_file).display()
            );
        }
        Commands::Serve { bind, ui_dir } => {
            let cfg = load_config(cfg_path.as_deref())?;
            let bind_addr = bind.unwrap_or_else(|| cfg.server.bind.clone());
            let control_token = ensure_secret_token(&cfg.server.control_token_file)?;
            let agent_token = ensure_secret_token(&cfg.server.agent_token_file)?;
            let db = Database::open(&expand_tilde(&cfg.server.db_path))?;
            let llm = build_llm_provider(cfg.llm.as_ref())?;

            let apo = cfg.apo.as_ref().and_then(|c| match ApoClient::from_config(c) {
                Ok(client) => Some(client),
                Err(e) => {
                    warn!(error = %e, "apo client disabled");
                    None
                }
            });
            if let Some(ref apo_client) = apo {
                let _poller = apo_client.clone().spawn_poller();
            }

            let bloom = cfg.bloom.as_ref().and_then(|c| match BloomClient::from_config(c) {
                Ok(client) => Some(client),
                Err(e) => {
                    warn!(error = %e, "bloom client disabled");
                    None
                }
            });
            let second_brain = cfg
                .second_brain
                .as_ref()
                .and_then(|c| match SecondBrainClient::from_config(c) {
                    Ok(client) => Some(client),
                    Err(e) => {
                        warn!(error = %e, "second_brain client disabled");
                        None
                    }
                });
            let telegram = cfg
                .telegram
                .as_ref()
                .and_then(|c| match TelegramClient::from_config(c) {
                    Ok(client) => Some(client),
                    Err(e) => {
                        warn!(error = %e, "telegram client disabled");
                        None
                    }
                });

            let outbox = OutboxWorker {
                db: db.clone(),
                apo: apo.clone(),
                bloom: bloom.clone(),
                second_brain: second_brain.clone(),
                telegram: telegram.clone(),
            };
            let _outbox_handle = outbox.spawn();

            let resolved_ui_dir = ui_dir
                .or_else(|| cfg.server.ui_dir.as_deref().map(expand_tilde))
                .or_else(|| {
                    let local = PathBuf::from("ui/dist");
                    local.exists().then_some(local)
                });

            let tailscale_user = cfg.server.tailscale_user.clone();
            let gate = Arc::new(DecisionGate::new(db, cfg, llm, apo, bloom, second_brain));
            if let Some(tg_client) = telegram {
                let _tg_handle = TelegramBotWorker::new(tg_client, gate.clone()).spawn();
            }
            let router = build_router(AppState {
                gate,
                control_token,
                agent_token,
                tailscale_user,
                ui_dir: resolved_ui_dir.clone(),
            });

            let listener = tokio::net::TcpListener::bind(&bind_addr)
                .await
                .with_context(|| format!("failed binding {}", bind_addr))?;
            info!(
                addr = %bind_addr,
                ui_dir = ?resolved_ui_dir,
                "dgate serving"
            );
            axum::serve(listener, router).await?;
        }
        Commands::SeedSample => {
            use decision_gate::db::models::*;
            use decision_gate::db::new_id;
            use decision_gate::taste::TasteUpsertInput;

            let cfg = load_config(cfg_path.as_deref())?;
            let db = Database::open(&expand_tilde(&cfg.server.db_path))?;

            let (d1, _) = db.insert_decision(
                &NewDecision {
                    id: new_id("dec"),
                    client_req_scope: Some("backend-worker".into()),
                    client_req_id: Some("sample-t2-auth".into()),
                    client_req_hash: Some("sample-hash-1".into()),
                    project_key: Some("DGATE".into()),
                    bloom_issue_key: Some("DGATE-4".into()),
                    apo_agent_id: Some("backend-worker".into()),
                    apo_thread_id: None,
                    session_id: Some("sess-sample-1".into()),
                    tainted: false,
                    risk_tier: 2,
                    escalation_reason: "irreversible".into(),
                    state: "pending_human".into(),
                    question: "Should the public billing webhook drop legacy v1 signature verification on Friday?".into(),
                    context_summary: Some("Zero v1 traffic recorded in the last 14 days, but two enterprise accounts still hold v1 webhook secrets.".into()),
                    options: vec![
                        DecisionOption {
                            id: "keep_dual".into(),
                            label: "Keep dual-verify 30 days".into(),
                            description: Some("Email both accounts before removing v1.".into()),
                        },
                        DecisionOption {
                            id: "drop_now".into(),
                            label: "Drop v1 Friday".into(),
                            description: Some("Enforce v2 signatures immediately.".into()),
                        },
                    ],
                    recommended_option: Some("keep_dual".into()),
                    lookup_meta: serde_json::json!({ "degraded_sources": [], "evidence_checked": 3 }),
                    resolution_source: None,
                    resolution_choice: None,
                    resolution_text: None,
                    resolution_refs: vec![],
                },
                "agent:backend-worker",
                &[],
            )?;

            let _ = db.insert_decision(
                &NewDecision {
                    id: new_id("dec"),
                    client_req_scope: Some("ui-worker".into()),
                    client_req_id: Some("sample-t1-cache".into()),
                    client_req_hash: Some("sample-hash-2".into()),
                    project_key: Some("BLOOM".into()),
                    bloom_issue_key: Some("BLOOM-19".into()),
                    apo_agent_id: Some("ui-worker".into()),
                    apo_thread_id: None,
                    session_id: Some("sess-sample-2".into()),
                    tainted: false,
                    risk_tier: 1,
                    escalation_reason: "checkpoint".into(),
                    state: "checkpoint_open".into(),
                    question: "Proceeded with client-side stale-while-revalidate caching on the roadmap list.".into(),
                    context_summary: Some("Draft PR #42 open; tests pass and revert is a single commit.".into()),
                    options: vec![],
                    recommended_option: Some("swr_cache".into()),
                    lookup_meta: serde_json::json!({ "degraded_sources": [], "evidence_checked": 2 }),
                    resolution_source: None,
                    resolution_choice: None,
                    resolution_text: None,
                    resolution_refs: vec![],
                },
                "agent:ui-worker",
                &[],
            )?;

            let _ = db.insert_proposal(
                &NewRuleProposal {
                    id: new_id("prop"),
                    source_decision_id: d1.id.clone(),
                    target_kind: "taste_rule".into(),
                    scope: PreferenceScope::User,
                    context_id: None,
                    dim_key: "deprecation_notice_window".into(),
                    label: "Deprecation notice window".into(),
                    proposed_rule: "Never break external webhook or API contracts without a 30-day notice window.".into(),
                    target_path: None,
                    source_quote: "Keep dual-verify 30 days".into(),
                    payload: serde_json::json!({
                        "dim": "deprecation_notice_window",
                        "polarity": "want",
                        "strength": "must",
                        "scope": "user"
                    }),
                },
                "promoter",
            );

            let _ = db.upsert_taste_rule(
                &TasteUpsertInput {
                    dim_key: "stateless_api".into(),
                    label: Some("Stateless API".into()),
                    kind: DimensionKind::Bool,
                    origin: DimensionOrigin::Discovered,
                    status: Some(DimensionStatus::Live),
                    scope: PreferenceScope::Context,
                    context_id: Some("DGATE".into()),
                    polarity: PreferencePolarity::Want,
                    strength: Some(PreferenceStrength::Must),
                    rule_summary: "Keep HTTP endpoints stateless with bearer auth rather than server sessions.".into(),
                    weight: Some(0.88),
                    quote: Some("Keep the API stateless".into()),
                    supersede: false,
                    source_decision_id: None,
                },
                &cfg.taste.decay,
                "human",
            )?;

            println!("Seeded sample decisions, checkpoint, ghost proposal, and taste rule.");
        }
        Commands::Mcp { hub } => {
            let cfg = load_config(cfg_path.as_deref())?;
            let hub_url = hub
                .or_else(|| std::env::var("DGATE_URL").ok())
                .or_else(|| cfg.server.hub_url.clone())
                .unwrap_or_else(|| format!("http://{}", cfg.server.bind));
            // Strictly use agent_token (never control_token) for MCP agent sessions.
            let token = std::env::var("DGATE_AGENT_TOKEN")
                .ok()
                .or_else(|| read_secret_file(&cfg.server.agent_token_file).ok());
            run_stdio_proxy(&hub_url, token.as_deref(), tokio::io::stdin(), tokio::io::stdout())
                .await?;
        }
        Commands::Inbox { project } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let mut url = format!("{}/v1/inbox", base);
            if let Some(p) = project {
                url.push_str(&format!("?project={}", urlencoding_simple(&p)));
            }
            let val: serde_json::Value = client
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                let decisions = val["decisions"].as_array().cloned().unwrap_or_default();
                let proposals = val["proposals"].as_array().cloned().unwrap_or_default();
                println!("Decisions ({}):", decisions.len());
                for d in decisions {
                    println!(
                        "  [{}] T{} {} (v{}) - {}",
                        d["id"].as_str().unwrap_or("?"),
                        d["risk_tier"].as_i64().unwrap_or(0),
                        d["state"].as_str().unwrap_or("?"),
                        d["version"].as_i64().unwrap_or(1),
                        d["question"].as_str().unwrap_or("")
                    );
                }
                println!("Ghost Proposals ({}):", proposals.len());
                for p in proposals {
                    println!(
                        "  [{}] ({}/{}) {} - \"{}\"",
                        p["id"].as_str().unwrap_or("?"),
                        p["target_kind"].as_str().unwrap_or("?"),
                        p["scope"].as_str().unwrap_or("?"),
                        p["proposed_rule"].as_str().unwrap_or(""),
                        p["source_quote"].as_str().unwrap_or("")
                    );
                }
            }
        }
        Commands::Reply {
            decision_id,
            version,
            choice,
            text,
        } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let val: serde_json::Value = client
                .post(format!("{}/v1/decisions/{}/resolve", base, decision_id))
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "version": version,
                    "choice": choice,
                    "reply_text": text,
                }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Proposals => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let val: serde_json::Value = client
                .get(format!("{}/v1/proposals?status=pending", base))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Approve {
            proposal_id,
            scope,
            target,
        } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let parsed_scope = scope.as_deref().map(PreferenceScope::parse);
            let val: serde_json::Value = client
                .post(format!("{}/v1/proposals/{}/approve", base, proposal_id))
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "scope": parsed_scope,
                    "target_kind": target,
                }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Dismiss { proposal_id } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let val: serde_json::Value = client
                .post(format!("{}/v1/proposals/{}/dismiss", base, proposal_id))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Taste { project } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let mut url = format!("{}/v1/taste", base);
            if let Some(p) = project {
                url.push_str(&format!("?project={}", urlencoding_simple(&p)));
            }
            let val: serde_json::Value = client
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::UndoTaste { rule_id } => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let val: serde_json::Value = client
                .post(format!("{}/v1/taste/{}/restore", base, rule_id))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::RequeueOutbox => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let val: serde_json::Value = client
                .post(format!("{}/v1/outbox/requeue", base))
                .bearer_auth(&token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        Commands::Doctor => {
            let (client, base, token) = build_cli_http(cfg_path.as_deref())?;
            let resp = client
                .get(format!("{}/v1/status", base))
                .bearer_auth(&token)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    let val: serde_json::Value = r.json().await?;
                    println!("dgate hub reachable at {}:\n{}", base, serde_json::to_string_pretty(&val)?);
                }
                Ok(r) => return Err(anyhow!("dgate returned HTTP {}", r.status())),
                Err(e) => return Err(anyhow!("cannot reach dgate at {}: {}", base, e)),
            }
        }
    }

    Ok(())
}

fn build_cli_http(cfg_path: Option<&std::path::Path>) -> Result<(reqwest::Client, String, String)> {
    let cfg = load_config(cfg_path)?;
    let base = std::env::var("DGATE_URL")
        .ok()
        .or_else(|| cfg.server.hub_url.clone())
        .unwrap_or_else(|| format!("http://{}", cfg.server.bind))
        .trim_end_matches('/')
        .to_string();
    let token = std::env::var("DGATE_CONTROL_TOKEN")
        .or_else(|_| std::env::var("DGATE_TOKEN"))
        .ok()
        .or_else(|| read_secret_file(&cfg.server.control_token_file).ok())
        .ok_or_else(|| anyhow!("missing DGATE_CONTROL_TOKEN or control token file; run `dgate init` first"))?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    Ok((client, base, token))
}

fn urlencoding_simple(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
