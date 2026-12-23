use crate::{
    backend::BackendClient,
    dsh,
    error::AppError,
    handoff::ExternalToolSchema,
    models::{AppStatus, Settings},
    probe_cache::ProbeCache,
    runtime::RuntimeHandle,
    sync,
};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::{AppHandle, Emitter};

pub struct AppState {
    pub data_dir: PathBuf,
    pub settings: RwLock<Settings>,
    pub status: RwLock<AppStatus>,
    pub probe_cache: RwLock<ProbeCache>,
    pub backend: RwLock<Option<Arc<BackendClient>>>,
    /// Tool schemas offered for each live OpenCode session. This is the
    /// authority used when translating native permission events into
    /// external handoffs.
    pub allowed_tools: RwLock<HashMap<String, Vec<ExternalToolSchema>>>,
    /// Parsed OpenCode events are forwarded to the active completion request so
    /// approval events can become external tool calls instead of being lost in
    /// the UI monitor.
    pub event_tx: tokio::sync::broadcast::Sender<serde_json::Value>,
    pub runtime: Mutex<Option<RuntimeHandle>>,
    pub runtime_starting: std::sync::atomic::AtomicBool,
    shutdown_started: std::sync::atomic::AtomicBool,
}

impl AppState {
    pub fn new() -> Result<Self, AppError> {
        let data_dir = data_dir();
        fs::create_dir_all(&data_dir)?;
        let settings_path = data_dir.join("settings.json");
        let settings = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let status = AppStatus::initial(&data_dir, &settings);
        let probe_cache = ProbeCache::load(&data_dir.join("probe-cache.json"));
        let (event_tx, _) = tokio::sync::broadcast::channel(256);
        Ok(Self {
            data_dir,
            settings: RwLock::new(settings),
            status: RwLock::new(status),
            probe_cache: RwLock::new(probe_cache),
            backend: RwLock::new(None),
            allowed_tools: RwLock::new(HashMap::new()),
            event_tx,
            runtime: Mutex::new(None),
            runtime_starting: std::sync::atomic::AtomicBool::new(false),
            shutdown_started: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn save_settings(&self) -> Result<(), AppError> {
        let text = serde_json::to_string_pretty(&*self.settings.read())?;
        atomic_write(&self.data_dir.join("settings.json"), &(text + "\n"))
    }

    pub fn publish(&self, app: &AppHandle) {
        let _ = app.emit("state-updated", self.status.read().clone());
    }

    /// Remove only Solstice-owned configuration and terminate the isolated
    /// runtime. Re-entrant calls are ignored so window/tray/exit paths can
    /// safely converge here.
    pub fn shutdown_cleanup(&self) {
        if self
            .shutdown_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let key = fs::read_to_string(self.data_dir.join("api-key")).unwrap_or_default();
        let endpoint = self.status.read().endpoint.clone();
        let workbuddy = self
            .settings
            .read()
            .models_file
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(default_models_file);
        if let Err(error) = sync::sync_workbuddy(
            &workbuddy,
            &[],
            &format!("{endpoint}/chat/completions"),
            key.trim(),
        ) {
            append_log(
                &self.data_dir,
                &format!("WorkBuddy shutdown cleanup failed: {error}"),
            );
        }
        let profiles = dsh::profiles(&dsh::dsh_home());
        if !profiles.is_empty() {
            if let Err(error) = dsh::sync(&profiles, &[], &endpoint, key.trim()) {
                append_log(
                    &self.data_dir,
                    &format!("DSH shutdown cleanup failed: {error}"),
                );
            }
        }
        self.backend.write().take();
        self.runtime.lock().take();
        let mut status = self.status.write();
        status.phase = "stopped".into();
        status.message = "Solstice 已退出，已清理自有配置".into();
        status.updated_at = crate::models::now();
    }
}

pub fn data_dir() -> PathBuf {
    if let Ok(value) = std::env::var("SOLSTICE_DATA_DIR") {
        return PathBuf::from(value);
    }
    if let Ok(value) = std::env::var("FERRY_DATA_DIR") {
        return PathBuf::from(value);
    }
    if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Solstice")
    } else if cfg!(target_os = "macos") {
        dirs_home().join("Library/Application Support/Solstice")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs_home().join(".config"))
            .join("Solstice")
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_models_file() -> PathBuf {
    if let Ok(value) = std::env::var("SOLSTICE_MODELS_FILE") {
        return PathBuf::from(value);
    }
    if let Ok(value) = std::env::var("FERRY_MODELS_FILE") {
        return PathBuf::from(value);
    }
    dirs_home().join(".workbuddy").join("models.json")
}

pub fn atomic_write(path: &Path, content: &str) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temp, content)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(temp, path)?;
    Ok(())
}

fn append_log(data_dir: &Path, message: &str) {
    use std::io::Write;
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("app.log"))
    {
        let _ = writeln!(file, "{} {message}", crate::models::now());
    }
}
