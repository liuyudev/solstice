use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub context: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub images: bool,
    pub toolcall: bool,
    pub reasoning: bool,
    pub chat_only: bool,
    pub status: ModelStatus,
    pub timing: Option<String>,
    #[serde(default)]
    pub variants: std::collections::HashMap<String, String>,
    /// Why the latest probe failed, using the original categories (`timeout`,
    /// `rate_limit`, `quota`, `access`, `error`). Absent for usable models.
    #[serde(default)]
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Available,
    ChatOnly,
    Pending,
    Checking,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Workbuddy,
    Dsh,
}

impl Default for Target {
    fn default() -> Self {
        Self::Dsh
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub target: Target,
    #[serde(default)]
    pub excluded_models: Vec<String>,
    #[serde(default)]
    pub models_file: Option<String>,
    #[serde(default)]
    pub use_system_proxy: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target: Target::Dsh,
            excluded_models: vec![],
            models_file: None,
            use_system_proxy: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppStatus {
    pub phase: String,
    pub message: String,
    pub endpoint: String,
    pub opencode_version: Option<String>,
    pub runtime_path: Option<String>,
    pub models: Vec<Model>,
    pub available_models: Vec<String>,
    pub excluded_models: Vec<String>,
    pub target: Target,
    pub models_file: Option<String>,
    pub dsh_home: String,
    pub dsh_profiles: Vec<String>,
    pub probe_running: bool,
    pub use_system_proxy: bool,
    pub sync_message: Option<String>,
    #[serde(default)]
    pub native_rejections: u64,
    #[serde(default)]
    pub last_native_tool: Option<String>,
    #[serde(default)]
    pub last_permission_error: Option<String>,
    #[serde(default)]
    pub last_handoff_status: Option<String>,
    #[serde(default)]
    pub last_handoff_proposal: Option<serde_json::Value>,
    #[serde(default)]
    pub pending_permissions: u64,
    #[serde(default)]
    pub last_event_type: Option<String>,
    #[serde(default)]
    pub active_sessions: u64,
    #[serde(default)]
    pub retry_state: Option<String>,
    #[serde(default)]
    pub last_event_error: Option<String>,
    #[serde(default)]
    pub last_event_at: Option<String>,
    pub updated_at: String,
}

impl AppStatus {
    pub fn initial(_data: &std::path::Path, settings: &Settings) -> Self {
        Self {
            phase: "starting".into(),
            message: "正在启动 Solstice 模型服务".into(),
            endpoint: "http://127.0.0.1:41980/v1".into(),
            opencode_version: None,
            runtime_path: None,
            models: vec![],
            available_models: vec![],
            excluded_models: settings.excluded_models.clone(),
            target: settings.target.clone(),
            models_file: settings.models_file.clone(),
            dsh_home: crate::dsh::dsh_home().to_string_lossy().into_owned(),
            dsh_profiles: vec![],
            probe_running: false,
            use_system_proxy: settings.use_system_proxy,
            sync_message: None,
            native_rejections: 0,
            last_native_tool: None,
            last_permission_error: None,
            last_handoff_status: None,
            last_handoff_proposal: None,
            pending_permissions: 0,
            last_event_type: None,
            active_sessions: 0,
            retry_state: None,
            last_event_error: None,
            last_event_at: None,
            updated_at: now(),
        }
    }
}

pub fn now() -> String {
    format!(
        "unix:{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    )
}
