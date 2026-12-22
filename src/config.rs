use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub apo: Option<ApoConfig>,
    #[serde(default)]
    pub bloom: Option<BloomConfig>,
    #[serde(default)]
    pub second_brain: Option<SecondBrainConfig>,
    #[serde(default)]
    pub llm: Option<LlmConfig>,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub taste: TasteConfig,
    #[serde(default)]
    pub skills: Option<SkillsConfig>,
    #[serde(default)]
    pub telegram: Option<TelegramConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_db_path")]
    pub db_path: String,
    #[serde(default = "default_control_token_file")]
    pub control_token_file: String,
    #[serde(default = "default_agent_token_file")]
    pub agent_token_file: String,
    #[serde(default = "default_operator_handle")]
    pub operator_handle: String,
    #[serde(default)]
    pub tailscale_user: Option<String>,
    #[serde(default)]
    pub hub_url: Option<String>,
    #[serde(default)]
    pub ui_dir: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            db_path: default_db_path(),
            control_token_file: default_control_token_file(),
            agent_token_file: default_agent_token_file(),
            operator_handle: default_operator_handle(),
            tailscale_user: None,
            hub_url: None,
            ui_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApoConfig {
    pub hub_url: String,
    pub control_token_file: String,
    #[serde(default)]
    pub host_token_file: Option<String>,
    #[serde(default = "default_dgate_agent_id")]
    pub agent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BloomConfig {
    pub mcp_url: String,
    #[serde(default)]
    pub token_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecondBrainConfig {
    pub url: String,
    #[serde(default)]
    pub reader_token_file: Option<String>,
    #[serde(default)]
    pub capturer_token_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default = "default_llm_provider")]
    pub provider: String, // "openai_compat" | "anthropic"
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_file: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "default_llm_timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_max_stuck_retries")]
    pub max_stuck_retries: u32,
    #[serde(default = "default_lookup_deadline_ms")]
    pub lookup_deadline_ms: u64,
    #[serde(default)]
    pub project_min_tiers: std::collections::HashMap<String, u8>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            max_stuck_retries: default_max_stuck_retries(),
            lookup_deadline_ms: default_lookup_deadline_ms(),
            project_min_tiers: std::collections::HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TasteConfig {
    #[serde(default)]
    pub decay: TasteDecayConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TasteDecayConfig {
    #[serde(default = "default_session_hl_actions")]
    pub session_half_life_actions: f64,
    #[serde(default = "default_session_hl_minutes")]
    pub session_half_life_minutes: f64,
    #[serde(default = "default_context_hl_actions")]
    pub context_half_life_actions: f64,
    #[serde(default = "default_context_hl_hours")]
    pub context_half_life_hours: f64,
    #[serde(default = "default_user_hl_actions")]
    pub user_half_life_actions: f64,
    #[serde(default = "default_user_hl_hours")]
    pub user_half_life_hours: f64,
    #[serde(default = "default_session_floor")]
    pub session_floor: f64,
    #[serde(default = "default_context_floor")]
    pub context_floor: f64,
    #[serde(default = "default_user_floor")]
    pub user_floor: f64,
}

impl Default for TasteDecayConfig {
    fn default() -> Self {
        Self {
            session_half_life_actions: default_session_hl_actions(),
            session_half_life_minutes: default_session_hl_minutes(),
            context_half_life_actions: default_context_hl_actions(),
            context_half_life_hours: default_context_hl_hours(),
            user_half_life_actions: default_user_hl_actions(),
            user_half_life_hours: default_user_hl_hours(),
            session_floor: default_session_floor(),
            context_floor: default_context_floor(),
            user_floor: default_user_floor(),
        }
    }
}

impl TasteDecayConfig {
    /// Exact defaults from `~/ideas/liquid-core/src/ontology.ts` for conformance testing.
    pub fn liquid_core_defaults() -> Self {
        Self {
            session_half_life_actions: 6.0,
            session_half_life_minutes: 15.0,
            context_half_life_actions: 20.0,
            context_half_life_hours: 24.0,
            user_half_life_actions: 80.0,
            user_half_life_hours: 30.0 * 24.0,
            session_floor: 0.0,
            context_floor: 0.12,
            user_floor: 0.35,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsConfig {
    pub repo_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramConfig {
    /// Path to file containing the BotFather token (or use `TELEGRAM_BOT_TOKEN` env var).
    #[serde(default)]
    pub bot_token_file: Option<String>,
    /// Single authorized operator Telegram chat ID. All other chats are ignored.
    pub allowed_chat_id: i64,
    /// Optional API base URL override (defaults to `https://api.telegram.org`).
    #[serde(default = "default_telegram_api_base")]
    pub api_base_url: String,
    /// Also push Tier-1 checkpoints to Telegram (defaults to false; Tier 2 only).
    #[serde(default)]
    pub notify_tier1: bool,
}

fn default_telegram_api_base() -> String {
    "https://api.telegram.org".to_string()
}

fn default_bind() -> String {
    "127.0.0.1:8787".to_string()
}
fn default_db_path() -> String {
    "~/.config/dgate/dgate.db".to_string()
}
fn default_control_token_file() -> String {
    "~/.config/dgate/control.token".to_string()
}
fn default_agent_token_file() -> String {
    "~/.config/dgate/agent.token".to_string()
}
fn default_operator_handle() -> String {
    "@operator".to_string()
}
fn default_dgate_agent_id() -> String {
    "dgate".to_string()
}
fn default_llm_provider() -> String {
    "openai_compat".to_string()
}
fn default_llm_timeout_ms() -> u64 {
    2500
}
fn default_max_stuck_retries() -> u32 {
    3
}
fn default_lookup_deadline_ms() -> u64 {
    2500
}
fn default_session_hl_actions() -> f64 {
    6.0
}
fn default_session_hl_minutes() -> f64 {
    15.0
}
fn default_context_hl_actions() -> f64 {
    30.0
}
fn default_context_hl_hours() -> f64 {
    336.0
}
fn default_user_hl_actions() -> f64 {
    120.0
}
fn default_user_hl_hours() -> f64 {
    2160.0
}
fn default_session_floor() -> f64 {
    0.0
}
fn default_context_floor() -> f64 {
    0.25
}
fn default_user_floor() -> f64 {
    0.50
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}

pub fn default_config_path() -> PathBuf {
    expand_tilde("~/.config/dgate/config.toml")
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

pub fn load_config(path: Option<&Path>) -> Result<Config> {
    let target = path
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    if !target.exists() {
        return Ok(Config::default());
    }
    let text = std::fs::read_to_string(&target)
        .with_context(|| format!("failed reading config {}", target.display()))?;
    let cfg: Config = toml::from_str(&text)
        .with_context(|| format!("failed parsing config {}", target.display()))?;
    Ok(cfg)
}

pub fn read_secret_file(path: &str) -> Result<String> {
    let p = expand_tilde(path);
    let raw = std::fs::read_to_string(&p)
        .with_context(|| format!("failed reading secret file {}", p.display()))?;
    let trimmed = raw.trim().to_string();
    anyhow::ensure!(!trimmed.is_empty(), "secret file {} is empty", p.display());
    Ok(trimmed)
}

pub fn ensure_secret_token(path: &str) -> Result<String> {
    let p = expand_tilde(path);
    if p.exists() {
        return read_secret_file(path);
    }
    if let Some(parent) = p.parent() {
        ensure_private_dir(parent)?;
    }
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&p)?;
        writeln!(f, "{}", token)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&p, format!("{}\n", token))?;
    }
    Ok(token)
}
