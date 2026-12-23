use crate::{
    app::{AppState, default_models_file},
    discovery, dsh,
    error::AppError,
    models::{AppStatus, Model, ModelStatus, Target},
    probe::probe_model,
    probe_cache::ProbeVerdict,
    sync::{self, target_label},
};
use tauri::{AppHandle, State};

fn sample_models() -> Vec<Model> {
    if let Ok(path) =
        std::env::var("SOLSTICE_MODELS_CATALOG").or_else(|_| std::env::var("FERRY_MODELS_CATALOG"))
    {
        if let Ok(models) = discovery::load_catalog(std::path::Path::new(&path)) {
            if !models.is_empty() {
                return models;
            }
        }
    }
    vec![
        Model {
            id: "opencode/big-pickle".into(),
            name: "Big Pickle".into(),
            context: Some(131072),
            input: Some(131072),
            output: Some(32768),
            images: false,
            toolcall: true,
            reasoning: true,
            chat_only: false,
            status: ModelStatus::Available,
            timing: Some("示例状态 · 等待首次检测".into()),
            variants: std::collections::HashMap::new(),
            category: None,
        },
        Model {
            id: "opencode/free-chat".into(),
            name: "Free Chat".into(),
            context: Some(65536),
            input: Some(65536),
            output: Some(16384),
            images: true,
            toolcall: false,
            reasoning: false,
            chat_only: true,
            status: ModelStatus::ChatOnly,
            timing: Some("缓存判定 · 仅对话".into()),
            variants: std::collections::HashMap::new(),
            category: None,
        },
    ]
}

fn selected_models(state: &AppState) -> Vec<Model> {
    let available = state.status.read().available_models.clone();
    let excluded = state.settings.read().excluded_models.clone();
    state
        .status
        .read()
        .models
        .clone()
        .into_iter()
        .filter(|model| available.contains(&model.id) && !excluded.contains(&model.id))
        .collect()
}

#[tauri::command]
pub fn get_state(state: State<'_, std::sync::Arc<AppState>>) -> AppStatus {
    state.status.read().clone()
}

#[tauri::command]
pub fn get_forward_secret(state: State<'_, std::sync::Arc<AppState>>) -> Result<String, AppError> {
    let secret = std::fs::read_to_string(state.data_dir.join("api-key"))
        .map_err(|error| AppError::Message(format!("无法读取转发口密钥：{error}")))?;
    Ok(secret.trim().to_owned())
}

#[tauri::command]
pub async fn refresh_models(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
) -> Result<AppStatus, AppError> {
    let backend = state.backend.read().clone();
    if backend.is_none()
        && state
            .runtime_starting
            .load(std::sync::atomic::Ordering::SeqCst)
    {
        // The isolated runtime is still booting; keep the current status
        // instead of publishing the offline sample catalogue as "ready".
        return Ok(state.status.read().clone());
    }
    let backend_models = if let Some(backend) = backend {
        backend.models().await.ok()
    } else {
        None
    };
    if let Some(models) = backend_models.as_ref() {
        let cache_path = state.data_dir.join("probe-cache.json");
        let _ = state.probe_cache.write().prune(models, &cache_path);
    }
    {
        let mut status = state.status.write();
        status.phase = "ready".into();
        status.message = if backend_models.is_some() {
            "运行中 · 已读取 OpenCode 免费模型".into()
        } else {
            "运行中 · 已读取免费模型（当前为迁移版目录）".into()
        };
        status.models = backend_models.unwrap_or_else(sample_models);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let cache = state.probe_cache.read();
        for model in &mut status.models {
            if model.status == ModelStatus::Pending && model.timing.is_none() {
                model.timing = Some("尚未检测".into());
            }
            if let Some(verdict) = cache.fresh(model, now) {
                model.chat_only = verdict.chat_only;
                model.status = if verdict.ok {
                    if verdict.chat_only {
                        ModelStatus::ChatOnly
                    } else {
                        ModelStatus::Available
                    }
                } else {
                    ModelStatus::Unavailable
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
            .filter(|m| matches!(m.status, ModelStatus::Available | ModelStatus::ChatOnly))
            .map(|m| m.id.clone())
            .collect();
        if status.models_file.is_none() {
            status.models_file = Some(default_models_file().to_string_lossy().into_owned());
        }
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(state.status.read().clone())
}

#[tauri::command]
pub async fn probe_models(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    model: Option<String>,
) -> Result<AppStatus, AppError> {
    let backend = state.backend.read().clone().ok_or_else(|| {
        AppError::Message(
            "OpenCode backend 尚未就绪，请先启动 runtime 或配置 SOLSTICE_OPENCODE_URL".into(),
        )
    })?;
    let candidates = {
        let status = state.status.read();
        match model.as_deref() {
            Some(id) => status
                .models
                .iter()
                .filter(|item| item.id == id)
                .cloned()
                .collect::<Vec<_>>(),
            None => status.models.clone(),
        }
    };
    if candidates.is_empty() {
        return Err(AppError::Message("模型不在当前目录中".into()));
    }
    {
        let mut status = state.status.write();
        status.probe_running = true;
        let selected_id = model.clone();
        for item in &mut status.models {
            if selected_id.as_deref().is_none() || selected_id.as_deref() == Some(item.id.as_str())
            {
                item.status = ModelStatus::Checking;
                item.category = None;
                item.timing = Some("正在检测…".into());
            }
        }
        status.message = model
            .map(|value| format!("正在检测 {value}"))
            .unwrap_or_else(|| "正在并发检测模型".into());
        status.updated_at = crate::models::now();
    }
    state.publish(&app);

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
    let mut tasks = tokio::task::JoinSet::new();
    for candidate in candidates {
        let backend = std::sync::Arc::clone(&backend);
        let permits = std::sync::Arc::clone(&semaphore);
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            probe_model(backend, candidate).await
        });
    }

    let cache_path = state.data_dir.join("probe-cache.json");
    let mut completed = 0usize;
    let mut usable = 0usize;
    while let Some(joined) = tasks.join_next().await {
        let Ok(result) = joined else {
            continue;
        };
        completed += 1;
        if result.ok {
            usable += 1;
        }
        let verdict = ProbeVerdict {
            ok: result.ok,
            chat_only: result.chat_only,
            category: result.category.clone(),
            message: result.message.clone(),
            duration_ms: Some(result.duration_ms),
            fingerprint: String::new(),
            at: 0,
        };
        if let Some(target) = state
            .status
            .read()
            .models
            .iter()
            .find(|item| item.id == result.model_id)
            .cloned()
        {
            let _ = state
                .probe_cache
                .write()
                .record(&target, verdict, &cache_path);
        }
        {
            let mut status = state.status.write();
            if let Some(target) = status
                .models
                .iter_mut()
                .find(|item| item.id == result.model_id)
            {
                target.chat_only = result.chat_only;
                target.status = if result.ok {
                    if result.chat_only {
                        ModelStatus::ChatOnly
                    } else {
                        ModelStatus::Available
                    }
                } else {
                    ModelStatus::Unavailable
                };
                target.timing = Some(format!(
                    "最近检测 · {} · {}",
                    crate::probe_cache::format_duration(Some(result.duration_ms)),
                    result.category
                ));
                target.category = (!result.ok).then(|| result.category.clone());
            }
            status.available_models = status
                .models
                .iter()
                .filter(|item| {
                    matches!(item.status, ModelStatus::Available | ModelStatus::ChatOnly)
                })
                .map(|item| item.id.clone())
                .collect();
            status.updated_at = crate::models::now();
        }
        state.publish(&app);
    }

    {
        let mut status = state.status.write();
        status.probe_running = false;
        status.phase = "ready".into();
        status.message = format!("检测完成 · {usable}/{completed} 个模型可用");
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(state.status.read().clone())
}

#[tauri::command]
pub fn select_model(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    model: String,
    selected: bool,
) -> Result<AppStatus, AppError> {
    if !state.status.read().available_models.contains(&model) {
        return Err(AppError::Message("只能选择已判定可用的模型".into()));
    }
    {
        let mut settings = state.settings.write();
        if selected {
            settings.excluded_models.retain(|id| id != &model);
        } else if !settings.excluded_models.contains(&model) {
            settings.excluded_models.push(model.clone());
        }
    }
    state.save_settings()?;
    let excluded_models = state.settings.read().excluded_models.clone();
    {
        let mut status = state.status.write();
        status.excluded_models = excluded_models;
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(state.status.read().clone())
}

#[tauri::command]
pub fn import_models(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    models_file: Option<String>,
) -> Result<serde_json::Value, AppError> {
    let target = state.settings.read().target.clone();
    let models = selected_models(&state);

    if matches!(target, Target::Dsh) {
        let key = std::fs::read_to_string(state.data_dir.join("api-key"))
            .unwrap_or_else(|_| "solstice-local-key".into());
        let profiles = dsh::profiles(&dsh::dsh_home());
        if profiles.is_empty() {
            return Err(AppError::Message(
                "未检测到 DSH profile；请先启动一次 DeepSeek Harness".into(),
            ));
        }
        let touched = dsh::sync(&profiles, &models, "http://127.0.0.1:41980/v1", key.trim())?;
        {
            let mut status = state.status.write();
            status.dsh_profiles = profiles
                .iter()
                .filter_map(|p| {
                    p.parent()
                        .and_then(|x| x.file_name())
                        .and_then(|x| x.to_str())
                        .map(str::to_owned)
                })
                .collect();
            status.sync_message = Some(format!("已写入 DSH {touched} 个 profile"));
            status.updated_at = crate::models::now();
        }
        state.publish(&app);
        return Ok(serde_json::json!({
            "changed": touched > 0,
            "count": models.len(),
            "target": "DSH",
            "profiles": touched
        }));
    }

    let path = models_file
        .map(std::path::PathBuf::from)
        .or_else(|| {
            state
                .settings
                .read()
                .models_file
                .clone()
                .map(std::path::PathBuf::from)
        })
        .unwrap_or_else(default_models_file);
    let key = std::fs::read_to_string(state.data_dir.join("api-key"))
        .unwrap_or_else(|_| "solstice-local-key".into());
    let (changed, count) = sync::sync_workbuddy(
        &path,
        &models,
        "http://127.0.0.1:41980/v1/chat/completions",
        key.trim(),
    )?;
    {
        let mut settings = state.settings.write();
        settings.models_file = Some(path.to_string_lossy().into_owned());
    }
    state.save_settings()?;
    {
        let mut status = state.status.write();
        status.models_file = Some(path.to_string_lossy().into_owned());
        status.sync_message = Some(if changed {
            format!("已写入 {count} 个模型到 WorkBuddy")
        } else {
            format!("WorkBuddy 配置已是最新，共 {count} 个模型")
        });
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(serde_json::json!({
        "changed": changed,
        "count": count,
        "target": target_label(&target)
    }))
}

#[tauri::command]
pub fn set_target(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    target: Target,
) -> Result<AppStatus, AppError> {
    {
        let mut settings = state.settings.write();
        settings.target = target.clone();
    }
    state.save_settings()?;
    {
        let mut status = state.status.write();
        status.target = target;
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(state.status.read().clone())
}

#[tauri::command]
pub fn set_system_proxy(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    enabled: bool,
) -> Result<AppStatus, AppError> {
    {
        let mut settings = state.settings.write();
        settings.use_system_proxy = enabled;
    }
    state.save_settings()?;
    {
        let mut status = state.status.write();
        status.use_system_proxy = enabled;
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    Ok(state.status.read().clone())
}

#[tauri::command]
pub async fn restart_service(
    app: AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
) -> Result<AppStatus, AppError> {
    // A restart must bring the isolated OpenCode runtime back, not just reload
    // the model list: the runtime is what failed when the user sees an error.
    {
        let mut status = state.status.write();
        status.phase = "starting".into();
        status.message = "正在重新启动隔离 OpenCode 服务".into();
        status.updated_at = crate::models::now();
    }
    state.publish(&app);
    let runtime_state = std::sync::Arc::clone(&state);
    crate::runtime::bootstrap(std::sync::Arc::clone(&runtime_state)).await;
    if state.backend.read().is_some() {
        refresh_models(app, state).await
    } else {
        let status = state.status.read().clone();
        Ok(status)
    }
}

#[tauri::command]
pub fn quit_app(app: AppHandle, state: State<'_, std::sync::Arc<AppState>>) {
    state.shutdown_cleanup();
    app.exit(0);
}
