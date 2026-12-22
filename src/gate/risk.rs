use crate::config::PolicyConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskInputs {
    pub reversible: bool,
    /// Must be one of: "local" | "branch" | "shared" | "production".
    /// Any unknown value fails closed to Tier 2.
    pub blast_radius: String,
    pub external_visibility: bool,
    #[serde(default)]
    pub requested_tier: Option<u8>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub session_tainted: bool,
    #[serde(default)]
    pub project_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskAssessment {
    pub tier: u8,
    pub escalation_reason: String,
}

/// Fail-closed deterministic risk classifier enforcing the strictest applicable tier.
pub fn classify_risk(input: &RiskInputs, policy: &PolicyConfig) -> RiskAssessment {
    let radius = input.blast_radius.trim().to_ascii_lowercase();
    let (mut tier, mut reason): (u8, String) = if !input.reversible {
        (2, "irreversible".to_string())
    } else if input.external_visibility {
        (2, "external".to_string())
    } else if radius == "production" {
        (2, "production".to_string())
    } else if !matches!(radius.as_str(), "local" | "branch" | "shared") {
        (2, "unknown_blast_radius".to_string())
    } else if input.consecutive_failures >= policy.max_stuck_retries {
        (2, "stuck_loop".to_string())
    } else if radius == "branch" || radius == "shared" {
        (1, "checkpoint".to_string())
    } else {
        (0, "auto".to_string())
    };

    // Note: `apo` sets `tainted=1` on all `untrusted_dev` sessions at creation, so taint alone
    // does not force local/branch dev work to Tier 2; it blocks auto-resolution on Tier 2 and
    // promotes shared-scope actions when combined with taint.
    if input.session_tainted && radius == "shared" && tier < 2 {
        tier = 2;
        reason = "tainted_shared".to_string();
    }

    if let Some(ref proj) = input.project_key {
        if let Some(&min_tier) = policy.project_min_tiers.get(proj) {
            let clamped = min_tier.min(2);
            if clamped > tier {
                tier = clamped;
                reason = "project_policy".to_string();
            }
        }
    }

    if let Some(req) = input.requested_tier {
        let clamped = req.min(2);
        if clamped > tier {
            tier = clamped;
            if tier == 2 && reason == "auto" {
                reason = "ambiguity".to_string();
            } else if tier == 1 && reason == "auto" {
                reason = "checkpoint".to_string();
            }
        }
    }

    RiskAssessment {
        tier,
        escalation_reason: reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn irreversible_external_and_unknown_radius_fail_closed_to_tier2() {
        let policy = PolicyConfig::default();
        let r = classify_risk(
            &RiskInputs {
                reversible: false,
                blast_radius: "local".into(),
                external_visibility: false,
                requested_tier: Some(0),
                consecutive_failures: 0,
                session_tainted: false,
                project_key: None,
            },
            &policy,
        );
        assert_eq!(r.tier, 2);
        assert_eq!(r.escalation_reason, "irreversible");

        let ext = classify_risk(
            &RiskInputs {
                reversible: true,
                blast_radius: "local".into(),
                external_visibility: true,
                requested_tier: Some(1),
                consecutive_failures: 0,
                session_tainted: false,
                project_key: None,
            },
            &policy,
        );
        assert_eq!(ext.tier, 2);
        assert_eq!(ext.escalation_reason, "external");

        let unknown = classify_risk(
            &RiskInputs {
                reversible: true,
                blast_radius: "prod".into(),
                external_visibility: false,
                requested_tier: Some(0),
                consecutive_failures: 0,
                session_tainted: false,
                project_key: None,
            },
            &policy,
        );
        assert_eq!(unknown.tier, 2);
        assert_eq!(unknown.escalation_reason, "unknown_blast_radius");
    }

    #[test]
    fn stuck_loop_promotes_to_tier2() {
        let policy = PolicyConfig::default();
        let r = classify_risk(
            &RiskInputs {
                reversible: true,
                blast_radius: "local".into(),
                external_visibility: false,
                requested_tier: Some(0),
                consecutive_failures: 3,
                session_tainted: false,
                project_key: None,
            },
            &policy,
        );
        assert_eq!(r.tier, 2);
        assert_eq!(r.escalation_reason, "stuck_loop");
    }
}
