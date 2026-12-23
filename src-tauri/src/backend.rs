use crate::{
    error::AppError,
    events::PermissionMonitor,
    handoff::{ExternalToolSchema, PropertyType},
    protocol::{
        AssistantFunction, AssistantMessage, AssistantToolCall, OpenCodeTokens, PreparedRequest,
        ToolChoice, decode_envelope,
    },
};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    sync::Weak,
};

pub struct BackendClient {
    base: String,
    username: String,
    password: String,
    client: Client,
    diagnostic_log: Option<std::path::PathBuf>,
    probe_root: Option<std::path::PathBuf>,
    permission_monitor: Option<PermissionMonitor>,
    app_state: Option<Weak<crate::app::AppState>>,
}

impl Drop for BackendClient {
    fn drop(&mut self) {
        if let Some(monitor) = self.permission_monitor.take() {
            monitor.abort();
        }
    }
}

impl BackendClient {
    pub fn from_env() -> Result<Option<Self>, AppError> {
        let Some(base) = std::env::var("SOLSTICE_OPENCODE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
        else {
            return Ok(None);
        };
        let username =
            std::env::var("SOLSTICE_OPENCODE_USERNAME").unwrap_or_else(|_| "opencode".into());
        let password = std::env::var("SOLSTICE_OPENCODE_PASSWORD").unwrap_or_default();
        Ok(Some(Self::new(&base, &username, &password)?))
    }

    pub fn new(base: &str, username: &str, password: &str) -> Result<Self, AppError> {
        if !is_loopback_url(base) {
            return Err(AppError::Message(
                "OpenCode URL must use localhost or a loopback IP".into(),
            ));
        }
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| {
                AppError::Message(format!("OpenCode HTTP client initialization failed: {e}"))
            })?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
            client,
            diagnostic_log: None,
            probe_root: None,
            permission_monitor: None,
            app_state: None,
        })
    }

    pub fn with_permission_monitor(mut self, app: std::sync::Arc<crate::app::AppState>) -> Self {
        self.app_state = Some(std::sync::Arc::downgrade(&app));
        self.permission_monitor = Some(PermissionMonitor::start(
            self.client.clone(),
            self.base.clone(),
            self.username.clone(),
            self.password.clone(),
            app,
        ));
        self
    }

    pub fn with_diagnostic_log(mut self, path: std::path::PathBuf) -> Self {
        self.diagnostic_log = Some(path);
        self
    }

    pub fn with_probe_root(mut self, path: std::path::PathBuf) -> Self {
        self.probe_root = Some(path);
        self
    }

    pub fn probe_root(&self) -> Option<&std::path::Path> {
        self.probe_root.as_deref()
    }

    /// Read the v1 health endpoint and reject any major version other than 1.
    pub async fn ensure_v1(&self) -> Result<String, AppError> {
        let health = self.get("/global/health").await?;
        let version = health
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::Message("OpenCode v1 health response did not contain version".into())
            })?
            .to_owned();
        if parse_major(&version) != Some(1) {
            return Err(AppError::Message(format!(
                "只支持 OpenCode v1，检测到 {version}；请安装最新 v1 版本"
            )));
        }
        if health.get("healthy").and_then(Value::as_bool) != Some(true) {
            return Err(AppError::Message("OpenCode v1 is not healthy".into()));
        }
        Ok(version)
    }

    /// Load the v1 free-model catalog from `/provider`.
    pub async fn models(&self) -> Result<Vec<crate::models::Model>, AppError> {
        let value = self.get("/provider").await?;
        let catalog: crate::discovery::ProviderCatalog = serde_json::from_value(value)?;
        let models = crate::discovery::free_models(&catalog);
        if models.is_empty() {
            return Err(AppError::Message("OpenCode v1 未返回免费模型".into()));
        }
        Ok(models)
    }

    pub async fn complete(
        &self,
        request: &PreparedRequest,
    ) -> Result<(AssistantMessage, Option<OpenCodeTokens>), AppError> {
        let permissions = json!([
            {"permission":"*","pattern":"*","action":"ask"},
            {"permission":"question","pattern":"*","action":"deny"},
            {"permission":"websearch","pattern":"*","action":"deny"},
            {"permission":"codesearch","pattern":"*","action":"deny"},
            {"permission":"webfetch","pattern":"*","action":"deny"},
            {"permission":"task","pattern":"*","action":"deny"},
            {"permission":"plan_enter","pattern":"*","action":"deny"},
            {"permission":"plan_exit","pattern":"*","action":"deny"},
            {"permission":"todowrite","pattern":"*","action":"deny"}
        ]);
        let session = self
            .post(
                "/session",
                &json!({"title":"Solstice","permission":permissions}),
            )
            .await?;
        let session_id = session
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::Message("OpenCode v1 session response missing id".into()))?
            .to_owned();
        if let Some(app) = self.app_state.as_ref().and_then(Weak::upgrade) {
            app.allowed_tools.write().insert(
                session_id.clone(),
                if is_probe_request(request) {
                    vec![]
                } else {
                    external_tool_schemas(request)
                },
            );
        }
        let route = format!("/session/{session_id}");

        let model_id = request
            .model
            .id
            .strip_prefix("opencode/")
            .unwrap_or(&request.model.id);
        let mut parts = vec![json!({
            "type": "text",
            "text": serde_json::to_string(&request.messages)?
        })];
        for image in &request.images {
            parts.push(json!({
                "type": "file",
                "mime": image.mime,
                "url": image.url,
                "filename": image.filename,
            }));
        }
        let mut payload = json!({
            "model": {"providerID":"opencode","modelID":model_id},
            "agent": if request.chat_only {"solstice-chat"} else {"solstice"},
            "system": request.system_prompt,
            "parts": parts,
        });
        if let Some(variant) = &request.reasoning_variant {
            payload["variant"] = json!(variant);
        }
        if !request.chat_only {
            payload["format"] = json!({
                "type": "json_schema",
                "retryCount": 0,
                "schema": envelope_schema(request),
            });
        }

        let outcome: Result<(Value, AssistantMessage), AppError> = async {
            let mut attempt = 0u8;
            loop {
                let response = self
                    .post_with_permission_handoff(&route, &payload, request, &session_id)
                    .await?;
                let handoff_misses = response
                    .get("__solsticeHandoffMisses")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                if response
                    .get("info")
                    .and_then(|info| info.get("finish"))
                    .and_then(Value::as_str)
                    == Some("length")
                    && attempt < 2
                    && !request.chat_only
                    && !is_probe_request(request)
                {
                    let prompt = if attempt == 0 {
                        "Your previous response was cut off by the output limit before the envelope was complete. Send it again in a much more compact form: content holds the conclusion, calls hold only the essential arguments, and keep reasoning to a minimum."
                            .to_owned()
                    } else {
                        let error = AppError::Protocol {
                            message: "Model output was truncated".into(),
                            status: 502,
                            code: "output_truncated".into(),
                        };
                        if !request.chat_only && !is_probe_request(request) {
                            if let Some(repaired) =
                                self.translate_envelope(request, &response, &error).await
                            {
                                break Ok((response, repaired));
                            }
                        }
                        crate::repair::resend_prompt(
                            Some(&json!({"code":"output_truncated","message":error.to_string()})),
                            None,
                            None,
                        )
                    };
                    payload["parts"] = json!([{"type":"text","text":prompt}]);
                    attempt += 1;
                    continue;
                }
                if let Some(upstream) = response
                    .get("info")
                    .and_then(|info| info.get("error"))
                    .filter(|upstream| {
                        request.chat_only
                            || upstream.get("name").and_then(Value::as_str)
                                != Some("StructuredOutputError")
                    })
                {
                    let message = upstream
                        .get("data")
                        .and_then(|data| data.get("message"))
                        .and_then(Value::as_str)
                        .or_else(|| upstream.get("message").and_then(Value::as_str))
                        .or_else(|| upstream.get("name").and_then(Value::as_str))
                        .unwrap_or("OpenCode model request failed");
                    let status = upstream
                        .get("data")
                        .and_then(|data| data.get("statusCode"))
                        .and_then(Value::as_u64)
                        .unwrap_or(502)
                        .min(u16::MAX as u64) as u16;
                    break Err(AppError::Protocol {
                        message: message.to_owned(),
                        status,
                        code: "model_error".into(),
                    });
                }
                let truncated = response
                    .get("info")
                    .and_then(|info| info.get("finish"))
                    .and_then(Value::as_str)
                    == Some("length");
                let text = extract_v1_text(&response).ok_or_else(|| AppError::Protocol {
                    message: "OpenCode v1 response missing structured/text output".into(),
                    status: 502,
                    code: "invalid_model_output".into(),
                });
                let result = if truncated {
                    Err(AppError::Protocol {
                        message: "Model output was truncated".into(),
                        status: 502,
                        code: "output_truncated".into(),
                    })
                } else {
                    match text {
                    Ok(text) if request.chat_only => Ok(AssistantMessage {
                        role: "assistant".into(),
                        content: Some(text),
                        tool_calls: None,
                    }),
                    Ok(text) => {
                        decode_envelope(&text, request).inspect_err(|_| self.log_rejected(&text))
                    }
                    Err(error) => Err(error),
                    }
                };
                match result {
                    Ok(message) => {
                        if message.tool_calls.is_none()
                            && !request.chat_only
                            && !is_probe_request(request)
                        {
                            if let Some(call) = self.translate_blocked_action(request, &response).await {
                                break Ok((response, call));
                            }
                        }
                        break Ok((response, message));
                    }
                    Err(error)
                        if attempt < 2
                            && !request.chat_only
                            && !is_probe_request(request)
                            && matches!(
                                &error,
                                AppError::Protocol { code, .. }
                                    if code == "invalid_model_output"
                                        || code == "invalid_tool_call"
                            ) =>
                    {
                        if attempt == 1 {
                            if handoff_misses.as_array().is_some_and(|misses| !misses.is_empty()) {
                                if let Some(repaired) = self
                                    .translate_blocked_action(request, &response)
                                    .await
                                {
                                    break Ok((response, repaired));
                                }
                            }
                            if let Some(repaired) =
                                self.translate_envelope(request, &response, &error).await
                            {
                                break Ok((response, repaired));
                            }
                        }
                        let prompt = if attempt == 0 {
                            "Your previous response failed the adapter JSON format check. No external tool has been executed from that response. Return the intended answer or external tool proposal using StructuredOutput with exactly {\"content\":\"a string, empty if only calling tools\",\"calls\":[{\"name\":\"an allowed external tool name\",\"arguments\":{}}]}. Both fields are required; use [] when no tools are needed. Do not invoke native tools, repeat external searches, or claim actions have completed. Preserve the external conversation and its existing tool results."
                                .to_owned()
                        } else {
                            crate::repair::resend_prompt(
                                Some(&json!({
                                    "code": error.code(),
                                    "message": error.to_string()
                                })),
                                None,
                                None,
                            )
                        };
                        payload["parts"] = json!([{"type":"text","text":prompt}]);
                        attempt += 1;
                    }
                    Err(error) => break Err(error),
                }
            }
        }
        .await;
        // Always stop the v1 session, whether the turn succeeded or not.
        let _ = self.post_empty(&format!("{route}/abort")).await;
        let _ = self.delete(&route).await;
        if let Some(app) = self.app_state.as_ref().and_then(Weak::upgrade) {
            app.allowed_tools.write().remove(&session_id);
        }
        let (response, message) = outcome?;
        if is_probe_request(request)
            && response
                .get("__solsticeProbeReadAllowed")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Err(AppError::Protocol {
                message: "The probe completed without an approved read of its disposable file"
                    .into(),
                status: 502,
                code: "probe_read_missing".into(),
            });
        }
        let tokens = response
            .get("info")
            .and_then(|info| info.get("tokens"))
            .cloned()
            .and_then(|value| serde_json::from_value::<OpenCodeTokens>(value).ok());
        Ok((message, tokens))
    }

    async fn post_with_permission_handoff(
        &self,
        route: &str,
        payload: &Value,
        request: &PreparedRequest,
        session_id: &str,
    ) -> Result<Value, AppError> {
        let Some(app) = self.app_state.as_ref().and_then(Weak::upgrade) else {
            return self.post(&format!("{route}/message"), payload).await;
        };
        let mut receiver = app.event_tx.subscribe();
        let mut handled = HashSet::new();
        let mut tool_parts = HashMap::<String, Value>::new();
        let mut handoff_misses = Vec::<Value>::new();
        let message_route = format!("{route}/message");
        let mut response = Box::pin(self.post(&message_route, payload));
        let mut probe_read_allowed = false;
        loop {
            tokio::select! {
                result = &mut response => {
                    let mut value = result?;
                    if !handoff_misses.is_empty() {
                        value["__solsticeHandoffMisses"] = Value::Array(handoff_misses);
                    }
                    if is_probe_request(request) {
                        value["__solsticeProbeReadAllowed"] = json!(probe_read_allowed);
                    }
                    return Ok(value);
                },
                event = receiver.recv() => {
                    let Ok(event) = event else { continue };
                    let event_type = event.get("type").and_then(Value::as_str);
                    let properties = event.get("properties").unwrap_or(&event);
                    if event_type == Some("message.part.updated") {
                        let part = properties.get("part").unwrap_or(properties);
                        let call_id = part.get("callID")
                            .or_else(|| part.get("callId"))
                            .or_else(|| part.get("call_id"))
                            .and_then(Value::as_str);
                        if part.get("type").and_then(Value::as_str) == Some("tool") {
                            if let Some(call_id) = call_id {
                                tool_parts.insert(call_id.to_owned(), part.clone());
                                if tool_parts.len() > 50 {
                                    if let Some(oldest) = tool_parts.keys().next().cloned() {
                                        tool_parts.remove(&oldest);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if event_type != Some("permission.asked") {
                        continue;
                    }
                    let event_session = properties
                        .get("sessionID")
                        .and_then(Value::as_str)
                        .or_else(|| properties.get("sessionId").and_then(Value::as_str));
                    if event_session != Some(session_id) {
                        continue;
                    }
                    let request_id = properties
                        .get("id")
                        .and_then(Value::as_str)
                        .or_else(|| properties.get("requestID").and_then(Value::as_str));
                    let key = request_id.unwrap_or("").to_owned();
                    if !handled.insert(key) {
                        continue;
                    }
                    let call_id = properties
                        .get("tool")
                        .and_then(|tool| tool.get("callID"))
                        .or_else(|| properties.get("tool").and_then(|tool| tool.get("callId")))
                        .or_else(|| properties.get("callID"))
                        .and_then(Value::as_str);
                    let action = call_id
                        .and_then(|call_id| tool_parts.get(call_id))
                        .map(|part| {
                            json!({
                                "tool": part.get("tool"),
                                "input": part.get("state").and_then(|state| state.get("input")).cloned().unwrap_or_else(|| json!({}))
                            })
                        });
                    let native = action
                        .as_ref()
                        .and_then(|action| action.get("tool"))
                        .and_then(Value::as_str)
                        .or_else(|| properties.get("permission").and_then(Value::as_str))
                        .unwrap_or("native tool");
                    let native = if native == "native tool"
                        && properties
                            .get("metadata")
                            .and_then(|metadata| metadata.get("command"))
                            .and_then(Value::as_str)
                            .is_some()
                    {
                        "bash"
                    } else {
                        native
                    };
                    if is_probe_request(request) {
                        let input = crate::handoff::handoff_input(action.as_ref(), Some(properties));
                        let probe_action = json!({"input": input});
                        let allowed = !probe_read_allowed
                            && native.eq_ignore_ascii_case("read")
                            && probe_read_matches(
                                request.probe_path.as_deref(),
                                Some(&probe_action),
                            );
                        let decision = if allowed { "once" } else { "reject" };
                        let message = if allowed {
                            "Solstice allows this one read of its disposable probe file."
                        } else {
                            "Solstice probe rejected a tool request that was not the exact disposable probe-file read."
                        };
                        let reply_error = if let Some(request_id) = request_id {
                            self.reply_permission_with(request_id, decision, message)
                                .await
                                .err()
                                .map(|error| error.to_string())
                        } else {
                            Some("permission event has no request id".into())
                        };
                        if let Some(error) = reply_error {
                            return Err(AppError::Protocol {
                                message: format!("Unable to reply to real probe permission: {error}"),
                                status: 502,
                                code: "native_tool_activity".into(),
                            });
                        }
                        if allowed {
                            probe_read_allowed = true;
                            continue;
                        }
                        return Err(AppError::Protocol {
                            message: "The model attempted a tool other than the one allowed for the real probe.".into(),
                            status: 502,
                            code: "native_tool_activity".into(),
                        });
                    }
                    if request.chat_only {
                        let refusal = crate::handoff::reject_feedback(
                            native,
                            "chat-only requests cannot use native tools",
                        );
                        let reply_error = if let Some(request_id) = request_id {
                            self.reply_permission(request_id, &refusal)
                                .await
                                .err()
                                .map(|error| error.to_string())
                        } else {
                            Some("permission event has no request id".into())
                        };
                        self.record_handoff_status(native, None, reply_error);
                        return Err(AppError::Protocol {
                            message: "Chat-only model attempted native tool use; execution blocked".into(),
                            status: 502,
                            code: "native_tool_activity".into(),
                        });
                    }
                    let schemas = external_tool_schemas(request);
                    let input = crate::handoff::handoff_input(action.as_ref(), Some(properties));
                    let proposal = crate::handoff::map_native(native, &input, &schemas);
                    let message = proposal.as_ref().map_or_else(
                        || crate::handoff::reject_feedback(native, "its arguments cannot be mapped onto an external tool schema supplied in this request"),
                        |_| "This native action is executed by the external client instead.".into(),
                    );
                    let reply_result = if let Some(request_id) = request_id {
                        self.reply_permission(request_id, &message).await
                    } else {
                        Err(AppError::Message("permission event has no request id".into()))
                    };
                    let reply_error = reply_result.err().map(|error| error.to_string());
                    self.record_handoff_status(native, proposal.as_ref(), reply_error.clone());
                    if let Some(proposal) = proposal {
                        let _ = self.post_empty(&format!("{route}/abort")).await;
                        let tokens = self
                            .get(&format!("/session/{session_id}/message?limit=1"))
                            .await
                            .ok()
                            .and_then(|messages| {
                                messages
                                    .as_array()?
                                    .iter()
                                    .find(|message| {
                                        message
                                            .get("info")
                                            .and_then(|info| info.get("role"))
                                            .and_then(Value::as_str)
                                            == Some("assistant")
                                    })?
                                    .get("info")?
                                    .get("tokens")
                                    .cloned()
                            });
                        let mut output = json!({
                            "info": {"structured": {"content":"", "calls":[{"name":proposal.name,"arguments":proposal.arguments}]}}
                        });
                        if let Some(tokens) = tokens {
                            output["info"]["tokens"] = tokens;
                        }
                        return Ok(output);
                    }
                    if native != "native tool" {
                        handoff_misses.push(json!({"native":native,"input":input}));
                    }
                    if reply_error.is_some() {
                        return Err(AppError::Protocol {
                            message: "Unable to reject native permission request safely".into(),
                            status: 502,
                            code: "native_tool_activity".into(),
                        });
                    }
                }
            }
        }
    }

    async fn reply_permission(&self, request_id: &str, message: &str) -> Result<Value, AppError> {
        self.reply_permission_with(request_id, "reject", message)
            .await
    }

    async fn reply_permission_with(
        &self,
        request_id: &str,
        reply: &str,
        message: &str,
    ) -> Result<Value, AppError> {
        self.post(
            &format!("/permission/{request_id}/reply"),
            &json!({"reply":reply, "message": message}),
        )
        .await
    }

    async fn translate_envelope(
        &self,
        request: &PreparedRequest,
        response: &Value,
        error: &AppError,
    ) -> Option<AssistantMessage> {
        if request.chat_only || is_probe_request(request) {
            return None;
        }
        let app = self.app_state.as_ref()?.upgrade()?;
        let available = app.status.read().available_models.clone();
        let models = app.status.read().models.clone();
        const PREFERRED: &[&str] = &[
            "opencode/big-pickle",
            "opencode/nemotron-3.5-lightning-free",
            "opencode/space-bunny-free",
            "opencode/mimo-v2.6-flash-free",
        ];
        let translator = PREFERRED
            .iter()
            .copied()
            .chain(available.iter().map(String::as_str))
            .filter(|id| *id != request.model.id && available.iter().any(|item| item == id))
            .find_map(|id| models.iter().find(|model| model.id == id).cloned())?;
        let material = json!({
            "finish": response.get("info").and_then(|info| info.get("finish")),
            "error": response.get("info").and_then(|info| info.get("error")),
            "structured": response.get("info").and_then(|info| info.get("structured")).or_else(|| response.get("structured")),
            "parts": response.get("parts").cloned().unwrap_or_else(|| json!([])),
            "adapterError": {"code":error.code(), "message":error.to_string()},
            "conversation": request.messages,
        });
        let tools = allowed_request_tools(request);
        let body = crate::repair::repair_body("envelope", &tools, &material, None);
        let translator_request = PreparedRequest {
            model: translator,
            messages: vec![crate::protocol::Message {
                role: "user".into(),
                content: Some(Value::String(body)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            tools: vec![],
            choice: ToolChoice::None,
            forced_tool: None,
            reasoning_variant: None,
            chat_only: true,
            images: vec![],
            parallel: false,
            system_prompt: crate::repair::REPAIR_SYSTEM.into(),
            probe_path: None,
        };
        let (reply, _) = tokio::time::timeout(
            Duration::from_secs(20),
            Box::pin(self.complete(&translator_request)),
        )
        .await
        .ok()?
        .ok()?;
        let candidate = crate::repair::extract_json(reply.content.as_deref()?)?;
        if candidate.get("unrepairable").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let content = candidate
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let calls = candidate.get("calls")?.as_array()?;
        let schemas = external_tool_schemas(request);
        let mut normalized_calls = Vec::with_capacity(calls.len());
        for call in calls {
            let action = call
                .get("function")
                .filter(|value| value.is_object())
                .unwrap_or(call);
            let proposal = crate::handoff::validate_action(action, &schemas).ok()?;
            normalized_calls.push(json!({"name":proposal.name,"arguments":proposal.arguments}));
        }
        decode_envelope(
            &json!({"content":content,"calls":normalized_calls}).to_string(),
            request,
        )
        .ok()
    }

    async fn translate_blocked_action(
        &self,
        request: &PreparedRequest,
        response: &Value,
    ) -> Option<AssistantMessage> {
        let misses = response.get("__solsticeHandoffMisses")?.clone();
        let app = self.app_state.as_ref()?.upgrade()?;
        let available = app.status.read().available_models.clone();
        let models = app.status.read().models.clone();
        const PREFERRED: &[&str] = &[
            "opencode/big-pickle",
            "opencode/nemotron-3.5-lightning-free",
            "opencode/space-bunny-free",
            "opencode/mimo-v2.6-flash-free",
        ];
        let translator = PREFERRED
            .iter()
            .copied()
            .chain(available.iter().map(String::as_str))
            .filter(|id| *id != request.model.id && available.iter().any(|item| item == id))
            .find_map(|id| models.iter().find(|model| model.id == id).cloned())?;
        let material = json!({
            "parts": response.get("parts").cloned().unwrap_or_else(|| json!([])),
            "structured": response.get("info").and_then(|info| info.get("structured")),
            "blocked": misses,
            "conversation": request.messages,
        });
        let tools = allowed_request_tools(request);
        let body = crate::repair::repair_body(
            "action",
            &tools,
            &material,
            response.get("__solsticeHandoffMisses"),
        );
        let translator_request = PreparedRequest {
            model: translator,
            messages: vec![crate::protocol::Message {
                role: "user".into(),
                content: Some(Value::String(body)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            tools: vec![],
            choice: ToolChoice::None,
            forced_tool: None,
            reasoning_variant: None,
            chat_only: true,
            images: vec![],
            parallel: false,
            system_prompt: crate::repair::REPAIR_SYSTEM.into(),
            probe_path: None,
        };
        let (reply, _) = tokio::time::timeout(
            Duration::from_secs(20),
            Box::pin(self.complete(&translator_request)),
        )
        .await
        .ok()?
        .ok()?;
        let candidate = crate::repair::extract_json(reply.content.as_deref()?)?;
        if candidate.get("unrepairable").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let schemas = external_tool_schemas(request);
        let action = crate::handoff::validate_action(&candidate, &schemas).ok()?;
        Some(AssistantMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![AssistantToolCall {
                id: format!("call_{}", uuid::Uuid::new_v4().simple()),
                kind: "function".into(),
                function: AssistantFunction {
                    name: action.name,
                    arguments: serde_json::to_string(&action.arguments).ok()?,
                },
            }]),
        })
    }

    fn record_handoff_status(
        &self,
        native: &str,
        proposal: Option<&crate::handoff::HandoffProposal>,
        permission_error: Option<String>,
    ) {
        let Some(app) = self.app_state.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let mut status = app.status.write();
        status.last_native_tool = Some(native.to_owned());
        if let Some(error) = permission_error {
            status.last_permission_error = Some(error);
            status.last_handoff_status = Some("native permission reply failed".into());
        } else {
            status.last_permission_error = None;
            status.native_rejections = status.native_rejections.saturating_add(1);
            if let Some(proposal) = proposal {
                status.last_handoff_proposal = Some(json!({
                    "name": proposal.name,
                    "arguments": proposal.arguments
                }));
                status.last_handoff_status = Some(
                    "external tool proposal returned; execution remains with the client".into(),
                );
            } else {
                status.last_handoff_status = Some(
                    "native action rejected; no safe external handoff schema was available".into(),
                );
            }
        }
        status.updated_at = crate::models::now();
    }

    fn log_rejected(&self, text: &str) {
        use std::io::Write;
        let Some(path) = &self.diagnostic_log else {
            return;
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let preview: String = text.chars().take(2000).collect();
            let _ = writeln!(file, "[solstice] rejected model reply: {preview}");
        }
    }

    async fn get(&self, path: &str) -> Result<Value, AppError> {
        self.send("GET", path, None).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, AppError> {
        self.send("POST", path, Some(body)).await
    }

    async fn post_empty(&self, path: &str) -> Result<Value, AppError> {
        self.send("POST", path, Some(&json!({}))).await
    }

    async fn delete(&self, path: &str) -> Result<Value, AppError> {
        self.send("DELETE", path, None).await
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, AppError> {
        let builder = match method {
            "GET" => self.client.get(format!("{}{}", self.base, path)),
            "POST" => self.client.post(format!("{}{}", self.base, path)),
            "DELETE" => self.client.delete(format!("{}{}", self.base, path)),
            _ => return Err(AppError::Message("unsupported HTTP method".into())),
        };
        let builder = builder.basic_auth(&self.username, Some(&self.password));
        let builder = if let Some(body) = body {
            builder.json(body)
        } else {
            builder
        };
        let response = builder
            .send()
            .await
            .map_err(|e| AppError::Message(format!("OpenCode request failed: {e}")))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| AppError::Message(format!("OpenCode response read failed: {e}")))?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            return Err(AppError::Protocol {
                message: format!("OpenCode HTTP {}: {}", status.as_u16(), body),
                status: if status.as_u16() >= 500 {
                    502
                } else {
                    status.as_u16()
                },
                code: "upstream_error".into(),
            });
        }
        if bytes.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| AppError::Message("OpenCode returned non-JSON response".into()))
    }
}

fn external_tool_schemas(request: &PreparedRequest) -> Vec<ExternalToolSchema> {
    allowed_request_tools(request)
        .iter()
        .map(|tool| {
            let parameters = tool.function.parameters.as_ref().and_then(Value::as_object);
            let properties = parameters
                .and_then(|parameters| parameters.get("properties"))
                .and_then(Value::as_object)
                .map(|properties| {
                    properties
                        .iter()
                        .map(|(name, schema)| (name.clone(), property_type(schema)))
                        .collect::<HashMap<_, _>>()
                })
                .unwrap_or_default();
            let required = parameters
                .and_then(|parameters| parameters.get("required"))
                .and_then(Value::as_array)
                .map(|required| {
                    required
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            ExternalToolSchema {
                name: tool.function.name.clone(),
                properties,
                required,
            }
        })
        .collect()
}

fn allowed_request_tools(request: &PreparedRequest) -> Vec<crate::protocol::Tool> {
    request
        .tools
        .iter()
        .filter(|tool| {
            request.choice != ToolChoice::None
                && request
                    .forced_tool
                    .as_deref()
                    .is_none_or(|forced| forced == tool.function.name)
        })
        .cloned()
        .collect()
}

fn property_type(value: &Value) -> PropertyType {
    match value.get("type").and_then(Value::as_str) {
        Some("string") => PropertyType::String,
        Some("number") | Some("integer") => PropertyType::Number,
        Some("boolean") => PropertyType::Boolean,
        Some("object") => PropertyType::Object,
        Some("array") => PropertyType::Array,
        _ => PropertyType::Any,
    }
}

fn is_probe_request(request: &PreparedRequest) -> bool {
    request.probe_path.is_some()
}

fn probe_read_matches(expected: Option<&str>, action: Option<&Value>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    let Some(input) = action.and_then(|action| action.get("input")) else {
        return false;
    };
    let Some(requested) = input
        .get("file_path")
        .or_else(|| input.get("filePath"))
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let expected = std::fs::canonicalize(expected);
    let requested = std::fs::canonicalize(requested);
    matches!((expected, requested), (Ok(expected), Ok(requested)) if expected == requested)
}

/// Only the major version matters for the v1 compatibility gate.
pub fn parse_major(version: &str) -> Option<u32> {
    let digits = version.trim_start_matches(|character: char| !character.is_ascii_digit());
    digits.split('.').next()?.parse().ok()
}

/// v1 StructuredOutput is returned either in `info.structured` (preferred) or as a
/// text part. Reasoning is intentionally not treated as answer text.
fn extract_v1_text(response: &Value) -> Option<String> {
    if let Some(value) = response.get("info").and_then(|info| info.get("structured")) {
        return Some(value.to_string());
    }
    if let Some(value) = response.get("structured") {
        return Some(value.to_string());
    }
    response
        .get("parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        part.get("text").and_then(Value::as_str)
                    } else if part.get("type").and_then(Value::as_str) == Some("tool")
                        && part.get("tool").and_then(Value::as_str) == Some("StructuredOutput")
                    {
                        part.get("state")
                            .and_then(|state| state.get("input"))
                            .and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("")
        })
}

/// Build the JSON schema for the external-call envelope, derived from the tools
/// actually supplied in this request.
fn envelope_schema(request: &PreparedRequest) -> Value {
    let items = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "const": tool.function.name},
                    "arguments": tool.function.parameters.clone().unwrap_or_else(|| json!({"type":"object"}))
                },
                "required": ["name", "arguments"],
                "additionalProperties": false
            })
        })
        .collect::<Vec<_>>();
    let mut calls = json!({"type": "array", "items": {"anyOf": items}});
    if request.parallel {
        // keep default single-item behaviour only when requested
    }
    if !request.parallel {
        calls["maxItems"] = json!(1);
    }
    if request.tools.is_empty() || request.choice == ToolChoice::None {
        calls["maxItems"] = json!(0);
    }
    if request.choice == ToolChoice::Required || request.forced_tool.is_some() {
        calls["minItems"] = json!(1);
    }
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "string"},
            "calls": calls
        },
        "required": ["content", "calls"],
        "additionalProperties": false
    })
}

fn is_loopback_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]")
    )
}

#[cfg(test)]
mod tests {
    use super::parse_major;

    #[test]
    fn only_major_one_is_accepted() {
        assert_eq!(parse_major("opencode v1.19.6"), Some(1));
        assert_eq!(parse_major("1.19.6"), Some(1));
        assert_eq!(parse_major("v2.4.3"), Some(2));
        assert_ne!(parse_major("v2.4.3"), Some(1));
    }

    #[test]
    fn accepts_loopback_and_rejects_remote_backend() {
        // is_loopback_url is private; keep the v1 gate covered by ensure_v1 tests elsewhere.
        assert!(super::is_loopback_url("http://127.0.0.1:4096"));
        assert!(super::is_loopback_url("http://localhost:4096"));
        assert!(!super::is_loopback_url("https://example.com"));
    }
}
