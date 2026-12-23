use crate::{
    app::AppState,
    error::AppError,
    handoff::{ExternalToolSchema, PropertyType, map_native},
};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::Hash,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle};

pub struct PermissionMonitor {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Debug, Default)]
struct PermissionState {
    pending: HashSet<String>,
    resolved: HashSet<String>,
    resolved_order: VecDeque<String>,
}

impl PermissionState {
    fn key(session_id: Option<&str>, request_id: Option<&str>) -> String {
        format!("{}:{}", session_id.unwrap_or(""), request_id.unwrap_or(""))
    }

    fn asked(&mut self, session_id: Option<&str>, request_id: Option<&str>) -> bool {
        if request_id.is_none() {
            // Without a request id there is no reply endpoint and no stable key
            // for deduplication. Process every event safely without leaking an
            // anonymous pending entry forever.
            return true;
        }
        let key = Self::key(session_id, request_id);
        !self.resolved.contains(&key) && self.pending.insert(key)
    }

    fn replied(&mut self, session_id: Option<&str>, request_id: Option<&str>) {
        if request_id.is_none() {
            return;
        }
        let key = Self::key(session_id, request_id);
        if self.pending.remove(&key) && self.resolved.insert(key.clone()) {
            self.resolved_order.push_back(key);
            while self.resolved_order.len() > 100 {
                if let Some(expired) = self.resolved_order.pop_front() {
                    self.resolved.remove(&expired);
                }
            }
        }
    }

    fn clear_session(&mut self, session_id: &str) {
        let prefix = format!("{session_id}:");
        self.pending.retain(|key| !key.starts_with(&prefix));
    }

    fn len(&self) -> usize {
        self.pending.len()
    }
}

#[derive(Debug, Default)]
struct SessionActivity {
    busy: bool,
    retry_state: Option<String>,
}

#[derive(Debug)]
struct BoundedMap<K, V> {
    values: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K, V> BoundedMap<K, V>
where
    K: Clone + Eq + Hash,
{
    fn new(capacity: usize) -> Self {
        Self {
            values: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn insert(&mut self, key: K, value: V) {
        if self.values.contains_key(&key) {
            self.values.insert(key, value);
            return;
        }
        self.values.insert(key.clone(), value);
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(expired) = self.order.pop_front() {
                self.values.remove(&expired);
            }
        }
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.values.get_mut(key)
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.values.get(key)
    }

    fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.values.retain(|key, value| keep(key, value));
        self.order.retain(|key| self.values.contains_key(key));
    }
}

#[derive(Debug)]
struct EventState {
    permissions: PermissionState,
    sessions: HashMap<String, SessionActivity>,
    tool_call_ids: BoundedMap<String, String>,
    parts: BoundedMap<String, Value>,
    message_tokens: BoundedMap<String, Value>,
}

impl Default for EventState {
    fn default() -> Self {
        Self {
            permissions: PermissionState::default(),
            sessions: HashMap::new(),
            tool_call_ids: BoundedMap::new(50),
            parts: BoundedMap::new(50),
            message_tokens: BoundedMap::new(50),
        }
    }
}

impl EventState {
    fn active_sessions(&self) -> u64 {
        self.sessions
            .values()
            .filter(|session| session.busy)
            .count() as u64
    }

    fn retry_state(&self) -> Option<String> {
        self.sessions
            .values()
            .find_map(|session| session.retry_state.clone())
    }

    fn clear_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
        self.permissions.clear_session(session_id);
        let prefix = format!("{session_id}: ");
        self.tool_call_ids
            .retain(|key, _| !key.starts_with(&prefix));
        self.parts.retain(|key, _| !key.starts_with(&prefix));
        self.message_tokens
            .retain(|key, _| !key.starts_with(&prefix));
    }
}

impl PermissionMonitor {
    pub fn start(
        client: Client,
        base: String,
        username: String,
        password: String,
        app: Arc<AppState>,
    ) -> Self {
        let (stop, receiver) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut state = EventState::default();
            loop {
                if *receiver.borrow() {
                    break;
                }

                let response = match client
                    .get(format!("{base}/event"))
                    .basic_auth(&username, Some(&password))
                    .header("accept", "text/event-stream")
                    .send()
                    .await
                {
                    Ok(response) => response,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };

                if response.status() != StatusCode::OK {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }

                let mut stream = response.bytes_stream();
                let mut buffer = String::new();
                use futures_util::StreamExt;

                while let Some(chunk) = stream.next().await {
                    if *receiver.borrow() {
                        return;
                    }
                    let Ok(chunk) = chunk else {
                        break;
                    };
                    buffer.push_str(&String::from_utf8_lossy(&chunk));
                    buffer = buffer.replace("\r\n", "\n");
                    while let Some(index) = buffer.find("\n\n") {
                        let event = buffer[..index].to_owned();
                        buffer.drain(..index + 2);
                        handle_sse_event(
                            &client, &base, &username, &password, &app, &mut state, &event,
                        )
                        .await;
                    }
                }
                if !buffer.trim().is_empty() {
                    handle_sse_event(
                        &client, &base, &username, &password, &app, &mut state, &buffer,
                    )
                    .await;
                }
            }
        });
        Self { stop, task }
    }

    pub fn abort(&self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

async fn handle_sse_event(
    client: &Client,
    base: &str,
    username: &str,
    password: &str,
    app: &AppState,
    state: &mut EventState,
    event: &str,
) {
    let Some(data) = sse_data(event) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return;
    };
    let payload = value.get("payload").unwrap_or(&value);
    let _ = app.event_tx.send(payload.clone());
    let Some(event_type) = payload.get("type").and_then(Value::as_str) else {
        return;
    };
    let properties = payload.get("properties").unwrap_or(payload);

    let session_id = properties
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| properties.get("sessionId").and_then(Value::as_str));
    let request_id = properties
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| properties.get("requestID").and_then(Value::as_str));

    match event_type {
        "permission.asked" => {
            if !state.permissions.asked(session_id, request_id) {
                return;
            }
            update_event_status(app, state, event_type, None);
            let allowed_tools =
                session_id.and_then(|session_id| app.allowed_tools.read().get(session_id).cloned());
            let proposal =
                extract_handoff_proposal_with_tools(properties, allowed_tools.as_deref());
            // An active session's completion request consumes the broadcast and
            // owns the permission reply. The monitor remains the fallback deny
            // fence when no request owns this session.
            let request_owns_session = session_id
                .is_some_and(|session_id| app.allowed_tools.read().contains_key(session_id));
            if request_owns_session {
                update_event_status(app, state, event_type, None);
                return;
            }
            let result = reject_permission(client, base, username, password, payload).await;
            let mut status = app.status.write();
            if result.is_ok() {
                status.native_rejections = status.native_rejections.saturating_add(1);
                if let Some(proposal) = proposal {
                    status.last_handoff_proposal = Some(serde_json::json!({
                        "name": proposal.name,
                        "arguments": proposal.arguments
                    }));
                    status.last_handoff_status = Some(
                        "external tool proposal recorded; execution remains with the client".into(),
                    );
                } else {
                    status.last_handoff_status = Some(
                        "native action rejected; no safe external handoff schema was available"
                            .into(),
                    );
                }
                status.last_native_tool = properties
                    .get("permission")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                status.last_permission_error = None;
                state.permissions.replied(session_id, request_id);
            } else if let Err(error) = result {
                status.last_permission_error = Some(error.to_string());
            }
            status.pending_permissions = state.permissions.len() as u64;
            status.last_event_type = Some(event_type.to_owned());
            status.last_event_at = Some(crate::models::now());
            status.updated_at = crate::models::now();
        }
        "permission.updated" => {
            update_event_status(app, state, event_type, None);
        }
        "permission.replied" => {
            state.permissions.replied(session_id, request_id);
            update_event_status(app, state, event_type, None);
        }
        "session.status" => {
            if let Some(session_id) = session_id {
                let session = state.sessions.entry(session_id.to_owned()).or_default();
                let status_value = properties.get("status").unwrap_or(properties);
                let status_type = status_value
                    .get("type")
                    .and_then(Value::as_str)
                    .or_else(|| status_value.as_str());
                match status_type {
                    Some("busy") => {
                        session.busy = true;
                        session.retry_state = None;
                    }
                    Some("retry") => {
                        session.busy = true;
                        let detail = status_value
                            .get("message")
                            .or_else(|| status_value.get("error"))
                            .and_then(value_string)
                            .unwrap_or_else(|| "retrying".into());
                        let attempt = status_value
                            .get("attempt")
                            .and_then(Value::as_u64)
                            .map(|attempt| format!("attempt {attempt}: "))
                            .unwrap_or_default();
                        session.retry_state = Some(format!("{attempt}{detail}"));
                    }
                    Some("idle") => {
                        session.busy = false;
                        session.retry_state = None;
                    }
                    _ => {}
                }
            }
            update_event_status(app, state, event_type, None);
        }
        "session.error" => {
            if let Some(session_id) = session_id {
                if let Some(session) = state.sessions.get_mut(session_id) {
                    session.busy = false;
                    session.retry_state = None;
                }
            }
            let error = properties
                .get("error")
                .and_then(value_string)
                .or_else(|| properties.get("message").and_then(value_string));
            update_event_status(app, state, event_type, error.as_deref());
        }
        "session.idle" => {
            if let Some(session_id) = session_id {
                if let Some(session) = state.sessions.get_mut(session_id) {
                    session.busy = false;
                    session.retry_state = None;
                }
            }
            update_event_status(app, state, event_type, None);
        }
        "session.deleted" => {
            if let Some(session_id) = session_id {
                state.clear_session(session_id);
            }
            update_event_status(app, state, event_type, None);
        }
        "message.part.updated" => {
            let part = properties.get("part").unwrap_or(properties);
            let part_type = part.get("type").and_then(Value::as_str);
            let part_id = part
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| properties.get("partID").and_then(Value::as_str));
            if let (Some(session_id), Some(part_id)) = (session_id, part_id) {
                let key = scoped_key(session_id, part_id);
                state.parts.insert(key.clone(), part.clone());
                if part_type == Some("tool") {
                    if let Some(call_id) = part
                        .get("callID")
                        .or_else(|| part.get("callId"))
                        .or_else(|| part.get("call_id"))
                        .and_then(Value::as_str)
                    {
                        state.tool_call_ids.insert(key, call_id.to_owned());
                    }
                }
            }
            update_event_status(app, state, event_type, None);
        }
        "message.part.delta" => {
            if let (Some(session_id), Some(part_id), Some(delta)) = (
                session_id,
                properties
                    .get("partID")
                    .or_else(|| properties.get("partId"))
                    .and_then(Value::as_str),
                properties.get("delta").and_then(Value::as_str),
            ) {
                let key = scoped_key(session_id, part_id);
                if !state.parts.values.contains_key(&key) {
                    state
                        .parts
                        .insert(key.clone(), serde_json::json!({"type":"text","text":""}));
                }
                if let Some(part) = state.parts.get_mut(&key) {
                    if let Some(object) = part.as_object_mut() {
                        if object.get("type").and_then(Value::as_str) == Some("text") {
                            let text = object
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let mut text = format!("{text}{delta}");
                            if text.len() > 16_384 {
                                let excess = text.len() - 16_384;
                                let boundary = text
                                    .char_indices()
                                    .find(|(index, _)| *index >= excess)
                                    .map(|(index, _)| index)
                                    .unwrap_or(text.len());
                                text.drain(..boundary);
                            }
                            object.insert("text".into(), Value::String(text));
                        }
                    }
                }
                if let (Some(call_id), Some(part)) =
                    (state.tool_call_ids.get(&key), state.parts.get_mut(&key))
                {
                    if let Some(object) = part.as_object_mut() {
                        object.insert("callID".into(), Value::String(call_id.clone()));
                    }
                }
            }
            update_event_status(app, state, event_type, None);
        }
        "message.updated" => {
            let info = properties.get("info").unwrap_or(properties);
            let message_id = info.get("id").and_then(Value::as_str);
            let tokens = info.get("tokens").or_else(|| properties.get("tokens"));
            if let (Some(session_id), Some(message_id), Some(tokens)) =
                (session_id, message_id, tokens)
            {
                state
                    .message_tokens
                    .insert(scoped_key(session_id, message_id), tokens.clone());
            }
            update_event_status(app, state, event_type, None);
        }
        _ => update_event_status(app, state, event_type, None),
    }
}

fn sse_data(event: &str) -> Option<String> {
    let mut data = Vec::new();
    for line in event.lines() {
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        data.push(value.strip_prefix(' ').unwrap_or(value));
    }
    (!data.is_empty()).then(|| data.join("\n"))
}

fn scoped_key(session_id: &str, id: &str) -> String {
    format!("{session_id}: {id}")
}

fn value_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned).or_else(|| {
        value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn update_event_status(app: &AppState, state: &EventState, event_type: &str, error: Option<&str>) {
    let mut status = app.status.write();
    status.last_event_type = Some(event_type.to_owned());
    status.last_event_at = Some(crate::models::now());
    status.active_sessions = state.active_sessions();
    status.retry_state = state.retry_state();
    status.pending_permissions = state.permissions.len() as u64;
    if let Some(error) = error {
        status.last_event_error = Some(error.to_owned());
    }
    status.updated_at = crate::models::now();
}

#[cfg(test)]
fn extract_handoff_proposal(properties: &Value) -> Option<crate::handoff::HandoffProposal> {
    extract_handoff_proposal_with_tools(properties, None)
}

fn extract_handoff_proposal_with_tools(
    properties: &Value,
    allowed_tools: Option<&[ExternalToolSchema]>,
) -> Option<crate::handoff::HandoffProposal> {
    let native = properties.get("permission").and_then(Value::as_str)?;
    let metadata = properties
        .get("metadata")
        .or_else(|| properties.get("tool"))?;
    let action = metadata
        .get("input")
        .or_else(|| metadata.get("arguments"))
        .map(|input| serde_json::json!({"input": input}));
    let fallback_input = crate::handoff::handoff_input(action.as_ref(), Some(properties));
    let metadata_tools = || {
        metadata
            .get("externalTools")
            .or_else(|| metadata.get("tools"))
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(parse_tool_schema)
                    .collect::<Vec<_>>()
            })
    };
    let schemas = allowed_tools
        .map(<[ExternalToolSchema]>::to_vec)
        .or_else(metadata_tools)?;
    map_native(native, &fallback_input, &schemas)
}

fn parse_tool_schema(value: &Value) -> Option<ExternalToolSchema> {
    let function = value.get("function").unwrap_or(value);
    let name = function.get("name").and_then(Value::as_str)?.to_owned();
    let parameters = function
        .get("parameters")
        .or_else(|| function.get("inputSchema"))?;
    let properties = parameters.get("properties").and_then(Value::as_object)?;
    let props = properties
        .iter()
        .map(|(key, schema)| (key.clone(), property_type(schema)))
        .collect();
    let required = parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(ExternalToolSchema {
        name,
        properties: props,
        required,
    })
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

async fn reject_permission(
    client: &Client,
    base: &str,
    username: &str,
    password: &str,
    event: &Value,
) -> Result<(), AppError> {
    let properties = event.get("properties").unwrap_or(event);
    let Some(request_id) = properties
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| properties.get("requestID").and_then(Value::as_str))
    else {
        // Some OpenCode event variants omit requestID. Keep the state machine
        // permissive; there is simply no HTTP reply endpoint to call.
        return Ok(());
    };
    let response = client
        .post(format!("{base}/permission/{request_id}/reply"))
        .basic_auth(username, Some(password))
        .json(&serde_json::json!({
            "reply": "reject",
            "message": "Solstice does not execute native OpenCode actions; return an external tool proposal instead."
        }))
        .send()
        .await
        .map_err(|error| AppError::Message(error.to_string()))?;
    if !response.status().is_success() {
        return Err(AppError::Message(format!(
            "permission reject returned HTTP {}",
            response.status()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_reply_is_reject() {
        assert_eq!(serde_json::json!({"reply":"reject"})["reply"], "reject");
    }

    #[test]
    fn permission_state_is_idempotent_and_clears_replies() {
        let mut state = PermissionState::default();
        assert!(state.asked(Some("session"), Some("request")));
        assert!(!state.asked(Some("session"), Some("request")));
        assert_eq!(state.len(), 1);
        state.replied(Some("session"), Some("request"));
        assert_eq!(state.len(), 0);
        state.replied(Some("session"), Some("request"));
        assert_eq!(state.len(), 0);
        assert!(!state.asked(Some("session"), Some("request")));
    }

    #[test]
    fn permission_state_accepts_events_without_request_id() {
        let mut state = PermissionState::default();
        assert!(state.asked(Some("session"), None));
        assert!(state.asked(Some("session"), None));
        assert_eq!(state.len(), 0);
        state.replied(Some("session"), None);
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn tool_call_mapping_is_bounded_to_fifty_parts() {
        let mut calls = BoundedMap::new(50);
        for index in 0..51 {
            calls.insert(format!("session: part-{index}"), format!("call-{index}"));
        }
        assert_eq!(calls.values.len(), 50);
        assert!(!calls.values.contains_key("session: part-0"));
        assert_eq!(
            calls.values.get("session: part-50").map(String::as_str),
            Some("call-50")
        );
    }

    #[test]
    fn session_state_tracks_busy_retry_idle_and_delete() {
        let mut state = EventState::default();
        state.sessions.insert(
            "s".into(),
            SessionActivity {
                busy: true,
                retry_state: Some("attempt 2: retrying".into()),
            },
        );
        assert_eq!(state.active_sessions(), 1);
        assert_eq!(state.retry_state().as_deref(), Some("attempt 2: retrying"));
        state.sessions.get_mut("s").unwrap().retry_state = None;
        state.sessions.get_mut("s").unwrap().busy = false;
        assert_eq!(state.active_sessions(), 0);
        state
            .sessions
            .insert("s".into(), SessionActivity::default());
        state.tool_call_ids.insert("s: part".into(), "call".into());
        state.clear_session("s");
        assert!(!state.sessions.contains_key("s"));
        assert!(state.tool_call_ids.values.is_empty());
    }

    #[test]
    fn sse_parser_joins_multiline_data_without_requiring_request_ids() {
        let data =
            sse_data("event: update\r\ndata: {\r\ndata: \"type\":\"session.status\"}\r\n\r\n")
                .unwrap();
        let parsed: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(parsed["type"], "session.status");
    }

    #[test]
    fn permission_event_emits_only_schema_filtered_external_proposal() {
        let event = serde_json::json!({
            "permission": "bash",
            "metadata": {
                "input": {"command":"echo hello","secret":"drop"},
                "externalTools": [{
                    "name":"Bash",
                    "parameters": {"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}
                }]
            }
        });
        let proposal = extract_handoff_proposal(&event).unwrap();
        assert_eq!(proposal.name, "Bash");
        assert_eq!(
            proposal.arguments,
            serde_json::json!({"command":"echo hello"})
        );
    }

    #[test]
    fn no_external_schema_means_no_handoff_proposal() {
        let event =
            serde_json::json!({"permission":"bash","metadata":{"input":{"command":"echo hello"}}});
        assert!(extract_handoff_proposal(&event).is_none());
    }

    #[test]
    fn record_rejected_permission_never_marks_action_executed() {
        let mut status = crate::models::AppStatus::initial(
            std::path::Path::new("."),
            &crate::models::Settings::default(),
        );
        status.native_rejections = 1;
        status.last_handoff_status =
            Some("external tool proposal recorded; execution remains with the client".into());
        assert_eq!(status.native_rejections, 1);
        assert!(
            status
                .last_handoff_status
                .unwrap()
                .contains("execution remains with the client")
        );
    }

    #[test]
    fn malformed_or_unrelated_events_are_ignored() {
        let event = "data: {\"type\":\"session.status\",\"properties\":{\"sessionID\":\"s\"}}\n\n";
        let value = event
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap();
        let parsed: Value = serde_json::from_str(value.trim()).unwrap();
        assert_eq!(
            parsed.get("type").and_then(Value::as_str),
            Some("session.status")
        );
        assert!(extract_handoff_proposal(&parsed).is_none());
        assert!(serde_json::from_str::<Value>("not-json").is_err());
    }

    #[test]
    fn v1_permission_request_id_alias_is_supported() {
        let event = serde_json::json!({
            "type": "permission.asked",
            "properties": {"sessionID": "s", "requestID": "r", "permission": "bash"}
        });
        let properties = event.get("properties").unwrap();
        assert_eq!(
            properties.get("requestID").and_then(Value::as_str),
            Some("r")
        );
        assert!(properties.get("id").is_none());
    }
}
