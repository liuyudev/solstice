use crate::{
    app::{AppState, default_models_file},
    dsh,
    error::AppError,
    models::{AppStatus, ModelStatus, Target},
    probe::probe_model,
    probe_cache::ProbeVerdict,
    protocol::{ChatRequest, completion, prepare, sse_body},
    sync,
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::Value;
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpListener;

#[derive(Clone)]
pub struct ServerContext {
    pub app: Arc<AppState>,
    pub key: String,
}

async fn auth(
    headers: HeaderMap,
    State(ctx): State<ServerContext>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let expected = format!("Bearer {}", ctx.key);
    if headers.get("origin").is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some(expected.as_str())
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}
async fn health(State(ctx): State<ServerContext>) -> Json<AppStatus> {
    Json(ctx.app.status.read().clone())
}
async fn models(State(ctx): State<ServerContext>) -> Json<Value> {
    let models = ctx.app.status.read().models.clone();
    Json(
        serde_json::json!({"object":"list","data":models.into_iter().filter(|model|matches!(model.status,crate::models::ModelStatus::Available|crate::models::ModelStatus::ChatOnly)).map(|model|serde_json::json!({"id":crate::protocol::client_model_id(&model),"object":"model","owned_by":"opencode","name":crate::protocol::client_model_id(&model)})).collect::<Vec<_>>() }),
    )
}
/// External clients may send the result of a previously returned function call
/// in the next Chat Completions request. The protocol layer preserves these
/// messages, and Solstice never executes them locally.
async fn chat_completions(
    State(ctx): State<ServerContext>,
    Json(body): Json<ChatRequest>,
) -> Response {
    let requested_model = body.model.clone();
    let streaming = body.stream.unwrap_or(false);
    let include_usage = body
        .stream_options
        .as_ref()
        .and_then(|options| options.include_usage)
        .unwrap_or(false);
    let models = ctx.app.status.read().models.clone();
    let prepared = match prepare(body, &models) {
        Ok(request) => request,
        Err(error) => return protocol_error_response(error).into_response(),
    };
    let Some(backend) = ctx.app.backend.read().clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE,Json(serde_json::json!({"error":{"message":"OpenCode backend is not connected in the Solstice runtime","type":"backend_unavailable","code":"backend_unavailable"}}))).into_response();
    };
    let (message, tokens) = match backend.complete(&prepared).await {
        Ok(value) => value,
        Err(error) => return protocol_error_response(error).into_response(),
    };
    let result = completion(&requested_model, message, tokens);
    if streaming {
        let body = sse_body(&result, include_usage);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from(body))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    Json(serde_json::to_value(result).unwrap_or_else(
        |_| serde_json::json!({"error":{"message":"failed to serialize completion"}}),
    ))
    .into_response()
}
fn protocol_error_response(error: AppError) -> (StatusCode, Json<Value>) {
    let status =
        StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(
            serde_json::json!({"error":{"message":error.to_string(),"type":error.code(),"code":error.code()}}),
        ),
    )
}
#[derive(Debug, Deserialize)]
struct SelectionRequest {
    model: String,
    selected: bool,
}
#[derive(Debug, Deserialize)]
struct TargetRequest {
    target: Target,
}
#[derive(Debug, Deserialize)]
struct ProxyRequest {
    enabled: bool,
}
#[derive(Debug, Deserialize)]
struct ImportRequest {
    #[serde(rename = "modelsFile")]
    models_file: Option<String>,
}
#[derive(Debug, Deserialize)]
struct ProbeRequest {
    model: Option<String>,
}

fn apply_cached_verdicts(app: &AppState, status: &mut AppStatus) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cache = app.probe_cache.read();
    for model in &mut status.models {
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
        .filter(|model| matches!(model.status, ModelStatus::Available | ModelStatus::ChatOnly))
        .map(|model| model.id.clone())
        .collect();
}

async fn admin_refresh(
    State(ctx): State<ServerContext>,
) -> Result<Json<AppStatus>, (StatusCode, Json<Value>)> {
    let backend = ctx.app.backend.read().clone().ok_or_else(|| {
        protocol_error_response(AppError::Message("OpenCode backend 尚未就绪".into()))
    })?;
    let models = backend.models().await.map_err(protocol_error_response)?;
    let mut status = ctx.app.status.write();
    status.phase = "ready".into();
    status.models = models;
    status.message = "运行中 · 已读取 OpenCode 免费模型".into();
    apply_cached_verdicts(&ctx.app, &mut status);
    status.updated_at = crate::models::now();
    Ok(Json(status.clone()))
}

async fn admin_probe(
    State(ctx): State<ServerContext>,
    Json(body): Json<ProbeRequest>,
) -> Result<Json<AppStatus>, (StatusCode, Json<Value>)> {
    let backend = ctx.app.backend.read().clone().ok_or_else(|| {
        protocol_error_response(AppError::Message("OpenCode backend 尚未就绪".into()))
    })?;
    let candidates = {
        let status = ctx.app.status.read();
        match body.model.as_deref() {
            Some(id) => status
                .models
                .iter()
                .filter(|model| model.id == id)
                .cloned()
                .collect::<Vec<_>>(),
            None => status.models.clone(),
        }
    };
    if candidates.is_empty() {
        return Err(protocol_error_response(AppError::Message(
            "模型不在当前目录中".into(),
        )));
    }
    let cache_path = ctx.app.data_dir.join("probe-cache.json");
    for candidate in candidates {
        let result = probe_model(std::sync::Arc::clone(&backend), candidate.clone()).await;
        let verdict = ProbeVerdict {
            ok: result.ok,
            chat_only: result.chat_only,
            category: result.category.clone(),
            message: result.message,
            duration_ms: Some(result.duration_ms),
            fingerprint: String::new(),
            at: 0,
        };
        let _ = ctx
            .app
            .probe_cache
            .write()
            .record(&candidate, verdict, &cache_path);
        let mut status = ctx.app.status.write();
        if let Some(model) = status
            .models
            .iter_mut()
            .find(|model| model.id == candidate.id)
        {
            model.chat_only = result.chat_only;
            model.status = if result.ok {
                if result.chat_only {
                    ModelStatus::ChatOnly
                } else {
                    ModelStatus::Available
                }
            } else {
                ModelStatus::Unavailable
            };
            model.timing = Some(format!(
                "最近检测 · {} · {}",
                crate::probe_cache::format_duration(Some(result.duration_ms)),
                result.category
            ));
            model.category = (!result.ok).then(|| result.category.clone());
        }
        status.available_models = status
            .models
            .iter()
            .filter(|model| matches!(model.status, ModelStatus::Available | ModelStatus::ChatOnly))
            .map(|model| model.id.clone())
            .collect();
        status.updated_at = crate::models::now();
    }
    Ok(Json(ctx.app.status.read().clone()))
}

async fn admin_selection(
    State(ctx): State<ServerContext>,
    Json(body): Json<SelectionRequest>,
) -> Result<Json<AppStatus>, (StatusCode, Json<Value>)> {
    {
        let mut settings = ctx.app.settings.write();
        if body.selected {
            settings.excluded_models.retain(|id| id != &body.model);
        } else if !settings.excluded_models.contains(&body.model) {
            settings.excluded_models.push(body.model);
        }
    }
    ctx.app.save_settings().map_err(protocol_error_response)?;
    let excluded = ctx.app.settings.read().excluded_models.clone();
    let mut status = ctx.app.status.write();
    status.excluded_models = excluded;
    status.updated_at = crate::models::now();
    Ok(Json(status.clone()))
}

async fn admin_target(
    State(ctx): State<ServerContext>,
    Json(body): Json<TargetRequest>,
) -> Result<Json<AppStatus>, (StatusCode, Json<Value>)> {
    ctx.app.settings.write().target = body.target.clone();
    ctx.app.save_settings().map_err(protocol_error_response)?;
    let mut status = ctx.app.status.write();
    status.target = body.target;
    status.updated_at = crate::models::now();
    Ok(Json(status.clone()))
}

async fn admin_proxy(
    State(ctx): State<ServerContext>,
    Json(body): Json<ProxyRequest>,
) -> Result<Json<AppStatus>, (StatusCode, Json<Value>)> {
    ctx.app.settings.write().use_system_proxy = body.enabled;
    ctx.app.save_settings().map_err(protocol_error_response)?;
    let mut status = ctx.app.status.write();
    status.use_system_proxy = body.enabled;
    status.updated_at = crate::models::now();
    Ok(Json(status.clone()))
}

async fn admin_import(
    State(ctx): State<ServerContext>,
    Json(body): Json<ImportRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let target = ctx.app.settings.read().target.clone();
    let available = ctx.app.status.read().available_models.clone();
    let excluded = ctx.app.settings.read().excluded_models.clone();
    let models = ctx
        .app
        .status
        .read()
        .models
        .clone()
        .into_iter()
        .filter(|model| available.contains(&model.id) && !excluded.contains(&model.id))
        .collect::<Vec<_>>();
    let key = std::fs::read_to_string(ctx.app.data_dir.join("api-key"))
        .unwrap_or_else(|_| "solstice-local-key".into());
    if target == Target::Dsh {
        let profiles = dsh::profiles(&dsh::dsh_home());
        if profiles.is_empty() {
            return Err(protocol_error_response(AppError::Message(
                "未检测到 DSH profile".into(),
            )));
        }
        let touched = dsh::sync(&profiles, &models, "http://127.0.0.1:41980/v1", key.trim())
            .map_err(protocol_error_response)?;
        return Ok(Json(
            serde_json::json!({"changed": touched > 0, "count": models.len(), "target": "DSH", "profiles": touched}),
        ));
    }
    let path = body
        .models_file
        .map(std::path::PathBuf::from)
        .or_else(|| {
            ctx.app
                .settings
                .read()
                .models_file
                .clone()
                .map(std::path::PathBuf::from)
        })
        .unwrap_or_else(default_models_file);
    let (changed, count) = sync::sync_workbuddy(
        &path,
        &models,
        "http://127.0.0.1:41980/v1/chat/completions",
        key.trim(),
    )
    .map_err(protocol_error_response)?;
    ctx.app.settings.write().models_file = Some(path.to_string_lossy().into_owned());
    ctx.app.save_settings().map_err(protocol_error_response)?;
    let mut status = ctx.app.status.write();
    status.models_file = Some(path.to_string_lossy().into_owned());
    status.sync_message = Some(format!("WorkBuddy 已写入 {count} 个模型"));
    status.updated_at = crate::models::now();
    Ok(Json(
        serde_json::json!({"changed": changed, "count": count, "target": "WorkBuddy"}),
    ))
}

async fn admin_find_config() -> Json<crate::config_finder::SearchResult> {
    Json(crate::config_finder::find_workbuddy_configs())
}

pub async fn start(app: Arc<AppState>) -> Result<(), String> {
    let key_path = app.data_dir.join("api-key");
    let key = match std::fs::read_to_string(&key_path) {
        Ok(value) => value.trim().to_owned(),
        Err(_) => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
            let generated = bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            std::fs::write(&key_path, &generated).map_err(|error| error.to_string())?;
            generated
        }
    };
    let port = std::env::var("SOLSTICE_PORT")
        .or_else(|_| std::env::var("FERRY_PORT"))
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(41980);
    app.status.write().endpoint = format!("http://127.0.0.1:{port}/v1");
    let ctx = ServerContext { app, key };
    let router = Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/admin/refresh", post(admin_refresh))
        .route("/admin/probe", post(admin_probe))
        .route("/admin/selection", post(admin_selection))
        .route("/admin/target", post(admin_target))
        .route("/admin/system-proxy", post(admin_proxy))
        .route("/admin/import", post(admin_import))
        .route("/admin/find-config", post(admin_find_config))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(ctx.clone(), auth))
        .with_state(ctx);
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .map_err(|error| error.to_string())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use tower::ServiceExt;

    async fn limited_body(_: Bytes) -> StatusCode {
        StatusCode::OK
    }

    fn test_context() -> ServerContext {
        ServerContext {
            app: Arc::new(AppState::new().unwrap()),
            key: "secret".into(),
        }
    }
    #[tokio::test]
    async fn protocol_rejects_unknown_model_before_backend() {
        let app = Arc::new(AppState::new().unwrap());
        app.status.write().models = vec![];
        let context = ServerContext {
            app,
            key: "secret".into(),
        };
        let router = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(context);
        let request = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"missing","messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn auth_rejects_missing_credentials_and_browser_origins() {
        let context = test_context();
        let router = Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(context, auth));

        let missing = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(missing).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        let browser = Request::builder()
            .uri("/health")
            .header("authorization", "Bearer secret")
            .header("origin", "http://localhost")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(browser).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn router_rejects_request_body_over_eight_mib() {
        let context = test_context();
        let router = Router::new()
            .route("/limited", post(limited_body))
            .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(context, auth));
        let oversized = Request::builder()
            .method("POST")
            .uri("/limited")
            .header("authorization", "Bearer secret")
            .header("content-type", "application/octet-stream")
            .body(Body::from(vec![0; 8 * 1024 * 1024 + 1]))
            .unwrap();
        assert_eq!(
            router.oneshot(oversized).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn protocol_errors_keep_status_and_openai_error_envelope() {
        let (status, Json(body)) = protocol_error_response(AppError::Protocol {
            message: "bad request fixture".into(),
            status: 400,
            code: "invalid_request".into(),
        });
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "invalid_request");
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(body["error"]["message"], "bad request fixture");
    }
}
