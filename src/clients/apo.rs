use crate::config::{read_secret_file, ApoConfig};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApoPeer {
    pub agent_id: String,
    pub addr: String,
    pub host_id: String,
    pub machine_label: String,
    pub tier: String,
    #[serde(default)]
    pub host_revoked: bool,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub tainted: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub status_summary: Option<String>,
    #[serde(default)]
    pub last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApoHalt {
    pub scope: String,
    pub reason: String,
    pub halted_at: String,
}

#[derive(Debug, Clone)]
struct ApoHostSession {
    agent_id: String,
    session_secret: String,
}

#[derive(Clone)]
pub struct ApoClient {
    http: reqwest::Client,
    hub_url: String,
    control_token: String,
    host_token: Option<String>,
    dgate_agent_id: String,
    runtime_sess_id: String,
    host_session: Arc<Mutex<Option<ApoHostSession>>>,
    peer_cache: Arc<RwLock<HashMap<String, ApoPeer>>>,
    halt_cache: Arc<RwLock<Vec<ApoHalt>>>,
}

impl ApoClient {
    pub fn new(
        hub_url: String,
        control_token: String,
        host_token: Option<String>,
        dgate_agent_id: String,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(2000))
            .timeout(Duration::from_millis(5000))
            .build()?;
        Ok(Self {
            http,
            hub_url: hub_url.trim_end_matches('/').to_string(),
            control_token,
            host_token,
            dgate_agent_id,
            runtime_sess_id: format!("dgate-{}", ulid::Ulid::new()),
            host_session: Arc::new(Mutex::new(None)),
            peer_cache: Arc::new(RwLock::new(HashMap::new())),
            halt_cache: Arc::new(RwLock::new(Vec::new())),
        })
    }

    pub fn from_config(cfg: &ApoConfig) -> Result<Self> {
        let control_token = read_secret_file(&cfg.control_token_file)?;
        let host_token = match &cfg.host_token_file {
            Some(f) => read_secret_file(f).ok(),
            None => None,
        };
        Self::new(
            cfg.hub_url.clone(),
            control_token,
            host_token,
            cfg.agent_id.clone(),
        )
    }

    /// Returns whether `agent_id` is tainted on APO. Unknown agents are conservatively treated as tainted.
    pub fn is_agent_tainted(&self, agent_id: &str) -> bool {
        self.peer_cache
            .read()
            .ok()
            .and_then(|m| m.get(agent_id).map(|p| p.tainted))
            .unwrap_or(true)
    }

    pub fn cached_peers(&self) -> Vec<ApoPeer> {
        self.peer_cache
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn cached_halts(&self) -> Vec<ApoHalt> {
        self.halt_cache
            .read()
            .map(|h| h.clone())
            .unwrap_or_default()
    }

    pub async fn refresh_peers(&self) -> Result<Vec<ApoPeer>> {
        let resp = self
            .http
            .get(format!("{}/v1/control/peers", self.hub_url))
            .bearer_auth(&self.control_token)
            .send()
            .await?
            .error_for_status()?;
        let body: Value = resp.json().await?;
        let raw_peers = body.get("peers").cloned().unwrap_or_else(|| body.clone());
        let peers: Vec<ApoPeer> = serde_json::from_value(raw_peers).unwrap_or_default();
        if let Ok(mut guard) = self.peer_cache.write() {
            guard.clear();
            for p in &peers {
                guard.insert(p.agent_id.clone(), p.clone());
            }
        }
        Ok(peers)
    }

    pub async fn refresh_halts(&self) -> Result<Vec<ApoHalt>> {
        let resp = self
            .http
            .get(format!("{}/v1/control/status", self.hub_url))
            .bearer_auth(&self.control_token)
            .send()
            .await?
            .error_for_status()?;
        let body: Value = resp.json().await?;
        let raw_halts = body
            .get("active_halts")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]));
        let halts: Vec<ApoHalt> = serde_json::from_value(raw_halts).unwrap_or_default();
        if let Ok(mut guard) = self.halt_cache.write() {
            *guard = halts.clone();
        }
        Ok(halts)
    }

    /// Background poller keeping peer taint state and active halts fresh.
    pub fn spawn_poller(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.refresh_peers().await {
                    debug!(error = %e, "apo peer poll failed");
                }
                if let Err(e) = self.refresh_halts().await {
                    debug!(error = %e, "apo halt poll failed");
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        })
    }

    pub async fn list_pending_approvals(&self) -> Result<Vec<Value>> {
        let resp = self
            .http
            .get(format!("{}/v1/control/approvals?status=pending", self.hub_url))
            .bearer_auth(&self.control_token)
            .send()
            .await?
            .error_for_status()?;
        let body: Value = resp.json().await?;
        Ok(body
            .get("approvals")
            .and_then(|a| a.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn decide_approval(&self, approval_id: &str, approve: bool, body: Value) -> Result<Value> {
        let verb = if approve { "approve" } else { "reject" };
        let resp = self
            .http
            .post(format!(
                "{}/v1/control/approvals/{}/{}",
                self.hub_url, approval_id, verb
            ))
            .bearer_auth(&self.control_token)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.json().await.unwrap_or(serde_json::json!({"ok": true})))
    }

    pub async fn halt(&self, scope: &str, reason: &str) -> Result<Value> {
        let resp = self
            .http
            .post(format!("{}/v1/control/halt", self.hub_url))
            .bearer_auth(&self.control_token)
            .json(&serde_json::json!({ "scope": scope, "reason": reason }))
            .send()
            .await?
            .error_for_status()?;
        let _ = self.refresh_halts().await;
        Ok(resp.json().await.unwrap_or(serde_json::json!({"ok": true})))
    }

    pub async fn resume(&self, scope: &str) -> Result<Value> {
        let resp = self
            .http
            .post(format!("{}/v1/control/resume", self.hub_url))
            .bearer_auth(&self.control_token)
            .json(&serde_json::json!({ "scope": scope }))
            .send()
            .await?
            .error_for_status()?;
        let _ = self.refresh_halts().await;
        Ok(resp.json().await.unwrap_or(serde_json::json!({"ok": true})))
    }

    /// Upsert `dgate`'s host session on APO to obtain a valid `session_secret` required by `send_message`.
    async fn ensure_host_session(&self) -> Result<ApoHostSession> {
        let mut guard = self.host_session.lock().await;
        if let Some(ref sess) = *guard {
            return Ok(sess.clone());
        }
        let host_token = self
            .host_token
            .as_deref()
            .ok_or_else(|| anyhow!("apo host_token_file is not configured for wakeup delivery"))?;

        let resp = self
            .http
            .post(format!("{}/v1/host/sessions/upsert", self.hub_url))
            .bearer_auth(host_token)
            .json(&serde_json::json!({
                "runtime": "dgate",
                "runtime_sess_id": self.runtime_sess_id,
                "preferred_agent_id": self.dgate_agent_id,
                "refresh_only": false,
            }))
            .send()
            .await?
            .error_for_status()?;
        let body: Value = resp.json().await?;
        let agent_id = body
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&self.dgate_agent_id)
            .to_string();
        let session_secret = body
            .get("session_secret")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("apo /v1/host/sessions/upsert returned no session_secret"))?
            .to_string();

        let sess = ApoHostSession {
            agent_id,
            session_secret,
        };
        *guard = Some(sess.clone());
        Ok(sess)
    }

    /// Push a `decision_resolution` message to a waiting agent via `dgate`'s enrolled host session.
    pub async fn deliver_decision_resolution(
        &self,
        to_agent_id: &str,
        decision_id: &str,
        body_text: &str,
        structured_payload: &Value,
        thread_id: Option<&str>,
    ) -> Result<Value> {
        let host_token = self
            .host_token
            .as_deref()
            .ok_or_else(|| anyhow!("apo host_token_file is not configured for wakeup delivery"))?;
        let sess = self.ensure_host_session().await?;

        let mut args = serde_json::json!({
            "agent_id": sess.agent_id,
            "session_secret": sess.session_secret,
            "to": to_agent_id,
            "kind": "decision_resolution",
            "subject": format!("Decision resolved: {}", decision_id),
            "body": body_text,
            "client_msg_id": format!("dgate-res-{}", decision_id),
            "structured_json": serde_json::to_string(structured_payload)?,
        });
        if let Some(tid) = thread_id {
            args["thread_id"] = Value::String(tid.to_string());
        }

        let rpc = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "send_message",
                "arguments": args,
            }
        });
        let resp = self
            .http
            .post(format!("{}/mcp", self.hub_url))
            .bearer_auth(host_token)
            .json(&rpc)
            .send()
            .await?
            .error_for_status()?;
        let val: Value = resp.json().await?;
        if let Some(err) = val.get("error") {
            // Clear cached session secret on auth failure so next attempt re-upserts
            if err.get("code").and_then(|c| c.as_i64()) == Some(-32001) {
                let mut guard = self.host_session.lock().await;
                *guard = None;
            }
            return Err(anyhow!("apo send_message error: {}", err));
        }
        Ok(val)
    }
}
