use crate::{
    app::AppState,
    backend::BackendClient,
    error::AppError,
    runtime_download::{artifact_from_env_or_url, download_verified},
};
use serde_json::json;
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

pub struct RuntimeHandle {
    pub child: Child,
    pub backend: Arc<BackendClient>,
    pub version: String,
    pub port: u16,
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub async fn bootstrap(state: Arc<AppState>) {
    if let Some(backend) = match BackendClient::from_env() {
        Ok(value) => value,
        Err(error) => {
            let mut status = state.status.write();
            status.phase = "error".into();
            status.message = format!("OpenCode backend 配置无效：{error}");
            return;
        }
    } {
        let version = match backend.ensure_v1().await {
            Ok(version) => version,
            Err(error) => {
                let mut status = state.status.write();
                status.phase = "error".into();
                status.message = format!("外部 OpenCode backend 版本不受支持：{error}");
                status.updated_at = crate::models::now();
                return;
            }
        };
        let backend = Arc::new(
            backend
                .with_probe_root(state.data_dir.join("probe"))
                .with_permission_monitor(Arc::clone(&state)),
        );
        *state.backend.write() = Some(Arc::clone(&backend));
        {
            let mut status = state.status.write();
            status.opencode_version = Some(version);
            status.message = "已连接外部 OpenCode v1 backend，正在读取模型目录".into();
            status.updated_at = crate::models::now();
        }
        if let Err(error) = load_models(&state).await {
            let mut status = state.status.write();
            status.phase = "error".into();
            status.message = format!("外部 OpenCode backend 模型目录读取失败：{error}");
            status.updated_at = crate::models::now();
        }
        return;
    }

    let binary = if let Some(path) = find_binary(&state.data_dir) {
        path
    } else {
        {
            let mut status = state.status.write();
            status.message = "正在获取 OpenCode v1 runtime 元数据".into();
            status.updated_at = crate::models::now();
        }
        let artifact = match artifact_from_env_or_url().await {
            Ok(Some(artifact)) => artifact,
            Ok(None) => {
                let mut status = state.status.write();
                status.phase = "error".into();
                status.message = "未找到 OpenCode v1 runtime 元数据；请检查网络或配置 SOLSTICE_OPENCODE_RUNTIME_METADATA".into();
                status.updated_at = crate::models::now();
                return;
            }
            Err(error) => {
                let mut status = state.status.write();
                status.phase = "error".into();
                status.message = format!("OpenCode v1 runtime 元数据获取失败：{error}");
                status.updated_at = crate::models::now();
                return;
            }
        };
        {
            let mut status = state.status.write();
            status.message = format!("正在下载 OpenCode v1 runtime {}", artifact.version);
            status.updated_at = crate::models::now();
        }
        match download_verified(&state.data_dir, &artifact).await {
            Ok(path) => path,
            Err(error) => {
                let mut status = state.status.write();
                status.phase = "error".into();
                status.message = format!("OpenCode v1 runtime 下载失败：{error}");
                status.updated_at = crate::models::now();
                return;
            }
        }
    };

    {
        let mut status = state.status.write();
        status.message = "正在启动隔离 OpenCode 服务".into();
        status.updated_at = crate::models::now();
    }
    state
        .runtime_starting
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let runtime_path = binary.to_string_lossy().into_owned();
    let state_for_start = Arc::clone(&state);
    let started =
        tauri::async_runtime::spawn_blocking(move || start_runtime(&binary, state_for_start)).await;
    match started {
        Ok(Ok(handle)) => {
            let version = handle.version.clone();
            let port = handle.port;
            let backend = Arc::clone(&handle.backend);
            *state.backend.write() = Some(backend);
            {
                let mut runtime = state.runtime.lock();
                *runtime = Some(handle);
            }
            {
                let mut status = state.status.write();
                status.opencode_version = Some(version.clone());
                status.runtime_path = Some(runtime_path);
                status.message = format!("运行中 · 隔离 OpenCode {version}（127.0.0.1:{port}）");
                status.updated_at = crate::models::now();
            }
            if let Err(error) = load_models(&state).await {
                let mut status = state.status.write();
                status.message =
                    format!("隔离 OpenCode {version} 已启动，但读取模型目录失败：{error}");
                status.updated_at = crate::models::now();
            }
        }
        Ok(Err(error)) => {
            let mut status = state.status.write();
            status.phase = "error".into();
            status.message = format!("OpenCode 启动失败：{error}");
            status.updated_at = crate::models::now();
        }
        Err(error) => {
            let mut status = state.status.write();
            status.phase = "error".into();
            status.message = format!("OpenCode 启动任务失败：{error}");
            status.updated_at = crate::models::now();
        }
    }
    state
        .runtime_starting
        .store(false, std::sync::atomic::Ordering::SeqCst);
}

pub fn find_binary(data_dir: &Path) -> Option<PathBuf> {
    let binary = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    // Only use binaries downloaded by Solstice itself. System OpenCode,
    // explicit path overrides, npm globals, mise, and PATH are deliberately
    // excluded so the protocol version cannot change underneath the app.
    let runtime_root = data_dir.join("runtime");
    if let Ok(entries) = fs::read_dir(runtime_root) {
        let mut candidates = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path().join(binary))
            .filter(|candidate| candidate.is_file() && is_v1_binary(candidate))
            .collect::<Vec<_>>();
        candidates.sort();
        return candidates.pop();
    }
    None
}

pub async fn load_models(state: &Arc<AppState>) -> Result<(), AppError> {
    let backend = state
        .backend
        .read()
        .clone()
        .ok_or_else(|| AppError::Message("OpenCode backend 尚未就绪".into()))?;
    let models = backend.models().await?;
    let cache_path = state.data_dir.join("probe-cache.json");
    let _ = state.probe_cache.write().prune(&models, &cache_path);
    let mut status = state.status.write();
    status.phase = "ready".into();
    status.models = models;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cache = state.probe_cache.read();
    for model in &mut status.models {
        if model.status == crate::models::ModelStatus::Pending && model.timing.is_none() {
            model.timing = Some("尚未检测".into());
        }
        if let Some(verdict) = cache.fresh(model, now) {
            model.chat_only = verdict.chat_only;
            model.status = if verdict.ok {
                if verdict.chat_only {
                    crate::models::ModelStatus::ChatOnly
                } else {
                    crate::models::ModelStatus::Available
                }
            } else {
                crate::models::ModelStatus::Unavailable
            };
            model.timing = Some(format!(
                "缓存判定 · {} · {}",
                crate::probe_cache::format_duration(verdict.duration_ms),
                verdict.category
            ));
            model.category = (!verdict.ok).then(|| verdict.category.clone());
        }
    }
    status.available_models = status
        .models
        .iter()
        .filter(|model| {
            matches!(
                model.status,
                crate::models::ModelStatus::Available | crate::models::ModelStatus::ChatOnly
            )
        })
        .map(|model| model.id.clone())
        .collect();
    status.updated_at = crate::models::now();
    Ok(())
}

fn is_v1_binary(path: &Path) -> bool {
    let mut command = Command::new(path);
    hide_windows_console(&mut command);
    let Ok(output) = command.arg("--version").output() else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout)
        .trim_start_matches(|character: char| !character.is_ascii_digit())
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        == Some(1)
}

fn start_runtime(binary: &Path, state: Arc<AppState>) -> Result<RuntimeHandle, AppError> {
    let mut version_command = Command::new(binary);
    hide_windows_console(&mut version_command);
    let version = version_command
        .arg("--version")
        .output()
        .map_err(|error| AppError::Message(format!("无法读取 OpenCode 版本：{error}")))?
        .stdout;
    let version = String::from_utf8_lossy(&version).trim().to_owned();
    if version.is_empty() {
        return Err(AppError::Message("OpenCode 版本输出为空".into()));
    }
    let major = version
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .split('.')
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| AppError::Message(format!("无法识别 OpenCode 版本：{version}")))?;
    if major != 1 {
        return Err(AppError::Message(format!(
            "当前仅支持 OpenCode v1，检测到 {version}；请安装最新 v1 版本"
        )));
    }
    // Keep the v1 runtime database separate from any legacy/v2 data that may
    // already exist in the application directory.
    let root = state.data_dir.join("opencode-v1");
    for directory in ["config", "data", "cache", "state", "project"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let mut refresh = Command::new(binary);
    refresh
        .args(["models", "opencode", "--refresh", "--pure"])
        .current_dir(root.join("project"));
    hide_windows_console(&mut refresh);
    configure_isolated_environment(&mut refresh, &root, None);
    let refresh = refresh
        .output()
        .map_err(|error| AppError::Message(format!("无法执行 OpenCode v1 模型刷新：{error}")))?;
    if !refresh.status.success() {
        return Err(AppError::Message(format!(
            "OpenCode v1 模型目录刷新失败：{}",
            String::from_utf8_lossy(&refresh.stderr).trim()
        )));
    }
    let port = free_port()?;
    let password = random_hex(24);
    let mut command = Command::new(binary);
    let port_string = port.to_string();
    // OpenCode v1 uses `models opencode --refresh --pure` and
    // `serve --pure`; v2 and newer binaries are rejected before this point.
    command.args([
        "serve",
        "--pure",
        "--hostname",
        "127.0.0.1",
        "--port",
        &port_string,
    ]);
    command.current_dir(root.join("project"));
    hide_windows_console(&mut command);
    configure_isolated_environment(&mut command, &root, Some(&password));
    let log_path = state.data_dir.join("opencode.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    command
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    let mut child = command
        .spawn()
        .map_err(|error| AppError::Message(format!("无法启动 OpenCode：{error}")))?;
    let backend = BackendClient::new(&format!("http://127.0.0.1:{port}"), "opencode", &password)?
        .with_diagnostic_log(state.data_dir.join("opencode.log"))
        .with_probe_root(root.join("project"))
        .with_permission_monitor(Arc::clone(&state));
    for _ in 0..120 {
        if child.try_wait().ok().flatten().is_some() {
            return Err(AppError::Message(format!(
                "OpenCode 进程提前退出（端口 {port}）"
            )));
        }
        // OpenCode v1 is ready when its health endpoint is healthy and reports
        // the same v1 version as the binary. The provider catalog is then read
        // through the v1 /provider endpoint.
        if let Ok(health) = tauri::async_runtime::block_on(async { backend.ensure_v1().await }) {
            if normalize_version(&health) == normalize_version(&version) {
                let models = tauri::async_runtime::block_on(async { backend.models().await })
                    .unwrap_or_default();
                if !models.is_empty() {
                    let mut status = state.status.write();
                    status.message = format!(
                        "运行中 · 隔离 OpenCode {version} 就绪，发现 {} 个免费模型",
                        models.len()
                    );
                    status.updated_at = crate::models::now();
                    return Ok(RuntimeHandle {
                        child,
                        backend: Arc::new(backend),
                        version,
                        port,
                    });
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    let _ = child.kill();
    Err(AppError::Message(
        "OpenCode 启动超时：模型目录在 120 秒内未就绪".into(),
    ))
}

fn free_port() -> Result<u16, AppError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn normalize_version(value: &str) -> String {
    let start = value
        .find(|character: char| character.is_ascii_digit())
        .unwrap_or(0);
    value[start..]
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_start_matches('v')
        .to_owned()
}

#[cfg(test)]
mod version_tests {
    use super::normalize_version;

    #[test]
    fn normalizes_cli_version_to_health_version() {
        assert_eq!(normalize_version("opencode v1.19.6"), "1.19.6");
        assert_eq!(normalize_version("1.19.6"), "1.19.6");
    }
}

fn configure_isolated_environment(command: &mut Command, root: &Path, password: Option<&str>) {
    let temp = root.join("temp");
    let _ = fs::create_dir_all(&temp);
    command.env_clear();
    command.env("HOME", root);
    command.env("USERPROFILE", root);
    command.env("APPDATA", root.join("config"));
    command.env("LOCALAPPDATA", root.join("data"));
    command.env("TEMP", &temp);
    command.env("TMP", &temp);
    command.env("TMPDIR", &temp);
    command.env("XDG_CONFIG_HOME", root.join("config"));
    command.env("XDG_DATA_HOME", root.join("data"));
    command.env("XDG_CACHE_HOME", root.join("cache"));
    command.env("XDG_STATE_HOME", root.join("state"));
    command.env("OPENCODE_DISABLE_AUTOUPDATE", "true");
    command.env("OPENCODE_DISABLE_PROJECT_CONFIG", "true");
    command.env("OPENCODE_DISABLE_CLAUDE_CODE", "true");
    command.env("OPENCODE_DISABLE_EXTERNAL_SKILLS", "true");
    command.env("OPENCODE_CONFIG_CONTENT", isolated_config());
    if let Some(password) = password {
        command.env("OPENCODE_SERVER_PASSWORD", password);
        command.env("OPENCODE_SERVER_USERNAME", "opencode");
    }
    if let Ok(system_root) = std::env::var("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
}

#[cfg(windows)]
fn hide_windows_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    // CREATE_NO_WINDOW prevents the console host from opening a visible
    // window for the bundled OpenCode console process.
    command.creation_flags(0x08000000);
}

#[cfg(not(windows))]
fn hide_windows_console(_command: &mut Command) {}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

// Native tools are denied outright rather than set to "ask": the approval
// monitor that used to reply to pending permissions is not migrated yet, so
// "ask" would leave the agent waiting until the probe deadline. Denying is
// also the stricter posture — the model can never act on the host and must
// return external actions through the JSON envelope.
fn isolated_config() -> String {
    json!({
        "permission": {"*":"deny","question":"deny","websearch":"deny","codesearch":"deny","webfetch":"deny","task":"deny","plan_enter":"deny","plan_exit":"deny","todowrite":"deny"},
        "autoupdate": false,
        "share": "disabled",
        "agent": {
            "solstice": {"mode":"primary","description":"External client inference only","prompt":"You are the reasoning component of an external assistant. Never invoke native OpenCode tools. Describe external tool calls only in the requested JSON response.","permission":{"*":"deny","question":"deny","websearch":"deny","codesearch":"deny","webfetch":"deny","task":"deny","plan_enter":"deny","plan_exit":"deny","todowrite":"deny"}},
            "solstice-chat": {"mode":"primary","description":"Text-only external conversation","prompt":"Reply in plain text to the external conversation. No tool use or local actions.","permission":{"*":"deny","question":"deny","websearch":"deny","codesearch":"deny","webfetch":"deny","task":"deny","plan_enter":"deny","plan_exit":"deny","todowrite":"deny"}}
        }
    }).to_string()
}
