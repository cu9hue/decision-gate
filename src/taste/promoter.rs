use crate::config::{expand_tilde, SkillsConfig, TasteDecayConfig};
use crate::db::models::*;
use crate::db::{new_id, Database};
use crate::taste::grounding::{validate_grounded_preference, verify_quote};
use crate::taste::TasteUpsertInput;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Validate raw LLM extractor output strictly against authenticated operator text,
/// reject any quote that appeared in untrusted agent fields (question, options, context),
/// default target_kind to `taste_rule` (operator chooses non-taste targets at approval time),
/// and insert pending Ghost Proposals into SQLite.
pub fn queue_proposals_from_operator_reply(
    db: &Database,
    decision: &Decision,
    operator_reply_text: &str,
    raw_items: &[serde_json::Value],
) -> Result<Vec<RuleProposal>, DgateError> {
    let mut untrusted_texts = vec![decision.question.as_str()];
    if let Some(ref ctx) = decision.context_summary {
        untrusted_texts.push(ctx.as_str());
    }
    for opt in &decision.options {
        untrusted_texts.push(opt.label.as_str());
        if let Some(ref desc) = opt.description {
            untrusted_texts.push(desc.as_str());
        }
    }

    let mut created = Vec::new();
    for raw in raw_items {
        let Some(pref) = validate_grounded_preference(operator_reply_text, raw) else {
            continue;
        };

        // Reject quotes copied from untrusted agent-authored question/options/context.
        if untrusted_texts
            .iter()
            .any(|src| verify_quote(src, &pref.quote))
        {
            continue;
        }

        let scope = pref.scope.unwrap_or(if decision.project_key.is_some() {
            PreferenceScope::Context
        } else {
            PreferenceScope::User
        });

        let context_id = match scope {
            PreferenceScope::User => None,
            PreferenceScope::Context => decision.project_key.clone(),
            PreferenceScope::Session => decision.session_id.clone(),
        };

        if db.is_dim_recently_dismissed(&pref.dim, context_id.as_deref())? {
            continue;
        }

        // Only the operator selects non-taste targets (`bloom_decision`, `second_brain_capture`, `skill_patch`)
        // at approval time; the extractor always lands proposals as `taste_rule`.
        let proposed_rule = pref.rule_summary.clone().unwrap_or_else(|| {
            format!(
                "{} ({}, {}): \"{}\"",
                pref.label,
                pref.polarity.as_str(),
                pref.strength.as_str(),
                pref.quote
            )
        });

        let prop = NewRuleProposal {
            id: new_id("prop"),
            source_decision_id: decision.id.clone(),
            target_kind: "taste_rule".to_string(),
            scope,
            context_id,
            dim_key: pref.dim.clone(),
            label: pref.label.clone(),
            proposed_rule,
            target_path: None,
            source_quote: pref.quote.clone(),
            payload: serde_json::to_value(&pref)?,
        };
        created.push(db.insert_proposal(&prop, "promoter")?);
    }
    Ok(created)
}

#[derive(Debug, Clone, Default)]
pub struct ApproveProposalOverrides {
    pub scope: Option<PreferenceScope>,
    pub target_kind: Option<String>,
    pub context_id: Option<String>,
    pub proposed_rule: Option<String>,
    pub target_path: Option<String>,
}

/// Approve a pending Ghost Proposal and apply it atomically to its target.
pub async fn approve_proposal(
    db: &Database,
    proposal_id: &str,
    overrides: &ApproveProposalOverrides,
    decay: &TasteDecayConfig,
    skills_cfg: Option<&SkillsConfig>,
) -> Result<RuleProposal, DgateError> {
    let prop = db
        .get_proposal(proposal_id)?
        .ok_or_else(|| DgateError::NotFound(format!("proposal {} not found", proposal_id)))?;
    if prop.status != "pending" {
        return Err(DgateError::Conflict(format!(
            "proposal {} is already {}",
            proposal_id, prop.status
        )));
    }

    let scope = overrides.scope.unwrap_or(prop.scope);
    let target_kind = overrides
        .target_kind
        .as_deref()
        .unwrap_or(&prop.target_kind);
    let context_id = overrides
        .context_id
        .clone()
        .or_else(|| prop.context_id.clone());
    let rule_summary = overrides
        .proposed_rule
        .clone()
        .unwrap_or_else(|| prop.proposed_rule.clone());

    match target_kind {
        "taste_rule" => {
            let polarity = prop
                .payload
                .get("polarity")
                .and_then(|v| v.as_str())
                .map(PreferencePolarity::parse)
                .unwrap_or(PreferencePolarity::Want);
            let strength = prop
                .payload
                .get("strength")
                .and_then(|v| v.as_str())
                .map(PreferenceStrength::parse)
                .unwrap_or(PreferenceStrength::Must);
            let kind = prop
                .payload
                .get("kind")
                .and_then(|v| v.as_str())
                .map(DimensionKind::parse)
                .unwrap_or(DimensionKind::Bool);
            let supersede = prop
                .payload
                .get("supersede")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let input = TasteUpsertInput {
                dim_key: prop.dim_key.clone(),
                label: Some(prop.label.clone()),
                kind,
                origin: DimensionOrigin::Discovered,
                status: Some(DimensionStatus::Live),
                scope,
                context_id,
                polarity,
                strength: Some(strength),
                rule_summary,
                weight: None,
                quote: Some(prop.source_quote.clone()),
                supersede,
                source_decision_id: Some(prop.source_decision_id.clone()),
            };

            db.approve_taste_proposal_atomic(proposal_id, &input, decay, "human")
        }
        "bloom_decision" => {
            let dec = db.get_decision(&prop.source_decision_id)?;
            let issue_key = dec.as_ref().and_then(|d| d.bloom_issue_key.clone());
            let project = context_id
                .clone()
                .or_else(|| dec.as_ref().and_then(|d| d.project_key.clone()))
                .or_else(|| {
                    issue_key
                        .as_deref()
                        .and_then(|k| k.split('-').next())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
                .ok_or_else(|| {
                    DgateError::BadRequest(
                        "bloom_decision promotion requires a project key (context_id, project_key, or bloom_issue_key)".to_string(),
                    )
                })?;
            let dedup = format!("prop:{}:bloom_decision", prop.id);
            let payload = serde_json::json!({
                "project": project,
                "title": prop.label,
                "dimension": prop.dim_key,
                "decision": rule_summary,
                "issue_key": issue_key,
                "rationale": format!("Source quote: \"{}\"", prop.source_quote),
                "source": format!("dgate:{}", prop.source_decision_id),
                "author": "dgate",
            });
            let applied = match issue_key.as_deref() {
                Some(k) => format!("bloom:{}:{}", project, k),
                None => format!("bloom:{}", project),
            };
            db.update_proposal_status(
                proposal_id,
                "pending",
                "approved",
                Some(&applied),
                &[(dedup, "bloom".to_string(), "add_decision".to_string(), payload)],
            )
        }
        "second_brain_capture" => {
            let dedup = format!("prop:{}:sb_capture", prop.id);
            let source_project = context_id
                .clone()
                .unwrap_or_else(|| "decision-gate".to_string());
            let payload = serde_json::json!({
                "title": format!("Decision preference: {}", prop.label),
                "source_project": source_project,
                "body": format!(
                    "# {}\n\n- **Rule:** {}\n- **Scope:** {} ({})\n- **Source quote:** \"{}\"\n- **Decision ID:** `{}`\n",
                    prop.label,
                    rule_summary,
                    scope.as_str(),
                    context_id.as_deref().unwrap_or("global"),
                    prop.source_quote,
                    prop.source_decision_id,
                ),
            });
            db.update_proposal_status(
                proposal_id,
                "pending",
                "approved",
                Some("second_brain:queued"),
                &[(
                    dedup,
                    "second_brain".to_string(),
                    "capture".to_string(),
                    payload,
                )],
            )
        }
        "skill_patch" => {
            let cfg = skills_cfg.ok_or_else(|| {
                DgateError::BadRequest("skills.repo_path is not configured".to_string())
            })?;
            let repo = expand_tilde(&cfg.repo_path);
            let prop_clone = prop.clone();
            let target_override = overrides.target_path.clone();
            let summary_clone = rule_summary.clone();

            let branch = tokio::task::spawn_blocking(move || {
                create_skill_patch_branch(
                    &repo,
                    &prop_clone,
                    target_override.as_deref(),
                    &summary_clone,
                )
            })
            .await
            .map_err(|e| DgateError::Internal(format!("skill_patch task join error: {}", e)))??;

            db.update_proposal_status(
                proposal_id,
                "pending",
                "approved",
                Some(&format!("git:{}", branch)),
                &[],
            )
        }
        other => Err(DgateError::BadRequest(format!(
            "unsupported target_kind: {}",
            other
        ))),
    }
}

fn sanitize_relative_target(raw: Option<&str>) -> Result<PathBuf, DgateError> {
    let s = raw.unwrap_or("PROPOSED_RULES.md").trim();
    if s.is_empty() || s.starts_with('-') {
        return Err(DgateError::BadRequest("invalid skill patch target_path".into()));
    }
    let p = Path::new(s);
    if p.is_absolute() {
        return Err(DgateError::BadRequest("target_path must be relative".into()));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(DgateError::BadRequest(
                    "target_path cannot contain parent traversal".into(),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(DgateError::BadRequest("empty skill patch target_path".into()));
    }
    Ok(clean)
}

fn ensure_no_symlink_escape(wt_root: &Path, target: &Path) -> Result<(), DgateError> {
    let canonical_root = wt_root
        .canonicalize()
        .map_err(|e| DgateError::Internal(format!("canonicalize worktree: {}", e)))?;
    let mut cursor = wt_root.to_path_buf();
    let rel = target
        .strip_prefix(wt_root)
        .map_err(|_| DgateError::BadRequest("target outside worktree".into()))?;
    for comp in rel.components() {
        cursor.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cursor) {
            if meta.file_type().is_symlink() {
                return Err(DgateError::BadRequest(
                    "refusing to write through symlink in skills repo".into(),
                ));
            }
            let canon = cursor
                .canonicalize()
                .map_err(|e| DgateError::Internal(format!("canonicalize component: {}", e)))?;
            if !canon.starts_with(&canonical_root) {
                return Err(DgateError::BadRequest(
                    "resolved path escapes worktree root".into(),
                ));
            }
        }
    }
    Ok(())
}

fn create_skill_patch_branch(
    repo_dir: &Path,
    prop: &RuleProposal,
    target_override: Option<&str>,
    rule_summary: &str,
) -> Result<String, DgateError> {
    if !repo_dir.exists() {
        return Err(DgateError::BadRequest(format!(
            "skills repo {} does not exist",
            repo_dir.display()
        )));
    }
    let rel_target = sanitize_relative_target(target_override.or(prop.target_path.as_deref()))?;
    let slug: String = prop
        .dim_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(24)
        .collect();
    let unique_suffix = ulid::Ulid::new().to_string();
    let short_suffix = &unique_suffix[unique_suffix.len().saturating_sub(8)..];
    let branch = format!("dgate/skill-{}-{}", slug, short_suffix.to_lowercase());

    // Prefer `main` if present, otherwise `HEAD`.
    let base_ref = if Command::new("git")
        .args(["rev-parse", "--verify", "refs/heads/main"])
        .current_dir(repo_dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        "main"
    } else {
        "HEAD"
    };

    let wt_dir = std::env::temp_dir().join(format!("dgate-wt-{}", short_suffix));
    let wt_add = Command::new("git")
        .args(["worktree", "add", "-b", &branch])
        .arg(&wt_dir)
        .arg(base_ref)
        .current_dir(repo_dir)
        .output()
        .map_err(|e| DgateError::Internal(format!("git worktree add failed: {}", e)))?;
    if !wt_add.status.success() {
        return Err(DgateError::Internal(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&wt_add.stderr)
        )));
    }

    let cleanup = |delete_branch: bool| {
        let _ = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&wt_dir)
            .current_dir(repo_dir)
            .output();
        if delete_branch {
            let _ = Command::new("git")
                .args(["branch", "-D", &branch])
                .current_dir(repo_dir)
                .output();
        }
    };

    let target_file = wt_dir.join(&rel_target);
    if let Err(e) = ensure_no_symlink_escape(&wt_dir, &target_file) {
        cleanup(true);
        return Err(e);
    }

    if let Some(parent) = target_file.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            cleanup(true);
            return Err(DgateError::Internal(format!("mkdir in worktree: {}", e)));
        }
    }
    if let Err(e) = ensure_no_symlink_escape(&wt_dir, &target_file) {
        cleanup(true);
        return Err(e);
    }

    let mut content = std::fs::read_to_string(&target_file).unwrap_or_default();
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!(
        "\n- **{}** (`{}`): {} (source quote: \"{}\")\n",
        prop.label, prop.dim_key, rule_summary, prop.source_quote
    ));
    if let Err(e) = std::fs::write(&target_file, content) {
        cleanup(true);
        return Err(DgateError::Internal(format!("write skill patch: {}", e)));
    }

    let add = Command::new("git")
        .args(["add", "--"])
        .arg(&rel_target)
        .current_dir(&wt_dir)
        .output()
        .map_err(|e| {
            cleanup(true);
            DgateError::Internal(format!("git add failed: {}", e))
        })?;
    if !add.status.success() {
        cleanup(true);
        return Err(DgateError::Internal(format!(
            "git add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        )));
    }

    // Disable repo hooks and GPG signing so background worker never hangs or runs arbitrary code.
    let commit = Command::new("git")
        .args([
            "-c",
            "user.name=decision-gate",
            "-c",
            "user.email=dgate@local",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            &format!("dgate: propose rule {} ({})", prop.dim_key, prop.id),
        ])
        .current_dir(&wt_dir)
        .output()
        .map_err(|e| {
            cleanup(true);
            DgateError::Internal(format!("git commit failed: {}", e))
        })?;

    if !commit.status.success() {
        cleanup(true);
        return Err(DgateError::Internal(format!(
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        )));
    }

    cleanup(false);
    Ok(branch)
}
