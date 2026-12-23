use crate::error::AppError;
use crate::models::Model;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct ProtocolError {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub code: String,
}

impl ProtocolError {
    pub fn new(message: impl Into<String>, status: u16, code: impl Into<String>) -> AppError {
        AppError::Protocol {
            message: message.into(),
            status,
            code: code.into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Option<Vec<Tool>>,
    pub tool_choice: Option<Value>,
    pub parallel_tool_calls: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub reasoning: Option<ReasoningRequest>,
    pub n: Option<u32>,
    pub stream: Option<bool>,
    pub stream_options: Option<StreamOptions>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReasoningRequest {
    pub effort: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct StreamOptions {
    pub include_usage: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Message {
    pub role: String,
    pub content: Option<Value>,
    pub tool_calls: Option<Vec<Value>>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionTool,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FunctionTool {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct PreparedRequest {
    pub model: Model,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub choice: ToolChoice,
    pub forced_tool: Option<String>,
    pub reasoning_variant: Option<String>,
    pub chat_only: bool,
    pub images: Vec<ImageAttachment>,
    pub parallel: bool,
    pub system_prompt: String,
    /// A probe request is allowed to execute one generated, disposable read
    /// operation so capability detection measures the runtime round trip.
    pub probe_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageAttachment {
    pub kind: String,
    pub mime: String,
    pub url: String,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<CompletionChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}
#[derive(Debug, Clone, Serialize)]
pub struct CompletionChoice {
    pub index: u32,
    pub message: AssistantMessage,
    pub finish_reason: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct AssistantMessage {
    pub role: String,
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<AssistantToolCall>>,
}
#[derive(Debug, Clone, Serialize)]
pub struct AssistantToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: AssistantFunction,
}
#[derive(Debug, Clone, Serialize)]
pub struct AssistantFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokenDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokenDetails>,
}
#[derive(Debug, Clone, Serialize)]
pub struct PromptTokenDetails {
    pub cached_tokens: u64,
}
#[derive(Debug, Clone, Serialize)]
pub struct CompletionTokenDetails {
    pub reasoning_tokens: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenCodeTokens {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cache: Option<OpenCodeCacheTokens>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct OpenCodeCacheTokens {
    pub read: Option<u64>,
    pub write: Option<u64>,
}

pub fn client_model_id(model: &Model) -> String {
    format!("Solstice · {}", model.name)
}

pub fn prepare(body: ChatRequest, models: &[Model]) -> Result<PreparedRequest, AppError> {
    if body.messages.is_empty() {
        return Err(ProtocolError::new(
            "messages must be a nonempty array",
            400,
            "invalid_request",
        ));
    }
    let model = models
        .iter()
        .find(|model| model.id == body.model || client_model_id(model) == body.model)
        .cloned()
        .ok_or_else(|| {
            ProtocolError::new(
                "Select an available free model from /v1/models",
                400,
                "model_not_found",
            )
        })?;
    if body.n.is_some_and(|value| value != 1) {
        return Err(ProtocolError::new(
            "Only n=1 is supported",
            400,
            "invalid_request",
        ));
    }
    let tools = body.tools.unwrap_or_default();
    if tools
        .iter()
        .any(|tool| tool.kind != "function" || tool.function.name.is_empty())
    {
        return Err(ProtocolError::new(
            "Only function tools are supported",
            400,
            "invalid_request",
        ));
    }
    let mut names = std::collections::HashSet::new();
    if tools
        .iter()
        .any(|tool| !names.insert(tool.function.name.clone()))
    {
        return Err(ProtocolError::new(
            "Duplicate tool names",
            400,
            "invalid_request",
        ));
    }
    let (choice, forced_tool) = parse_tool_choice(body.tool_choice.as_ref(), &tools)?;
    if choice == ToolChoice::Required && tools.is_empty() {
        return Err(ProtocolError::new(
            "Requested tool is unavailable",
            400,
            "invalid_request",
        ));
    }
    if forced_tool
        .as_ref()
        .is_some_and(|forced| tools.iter().all(|tool| &tool.function.name != forced))
    {
        return Err(ProtocolError::new(
            "Requested tool is unavailable",
            400,
            "invalid_request",
        ));
    }
    let requested_effort = body
        .reasoning_effort
        .or_else(|| body.reasoning.and_then(|reasoning| reasoning.effort));
    let reasoning_variant = requested_effort
        .as_ref()
        .and_then(|effort| model.variants.get(effort).cloned());
    let default_reasoning =
        model.reasoning && model.variants.is_empty() && requested_effort.is_some();
    if requested_effort.is_some() && !default_reasoning && reasoning_variant.is_none() {
        return Err(ProtocolError::new(
            "Requested reasoning effort is not available for this model",
            400,
            "unsupported_reasoning_effort",
        ));
    }
    let (messages, images) = normalize_messages(&model, body.messages)?;
    if model.chat_only
        && (!tools.is_empty() || forced_tool.is_some() || choice == ToolChoice::Required)
    {
        return Err(ProtocolError::new(
            "此模型仅支持普通对话，不支持 WorkBuddy 工具；请切换支持工具的模型",
            400,
            "tools_not_supported",
        ));
    }
    let system_prompt = if model.chat_only {
        "Continue the conversation provided as JSON. Reply in plain text. You have no tools. Do not invoke native tools or claim to execute actions.".to_owned()
    } else {
        build_system_prompt(
            &tools,
            &choice,
            forced_tool.as_deref(),
            body.parallel_tool_calls != Some(false),
        )
    };
    Ok(PreparedRequest {
        model: model.clone(),
        messages,
        tools,
        choice,
        forced_tool,
        reasoning_variant,
        chat_only: model.chat_only,
        images,
        parallel: body.parallel_tool_calls != Some(false),
        system_prompt,
        probe_path: None,
    })
}

fn parse_tool_choice(
    value: Option<&Value>,
    tools: &[Tool],
) -> Result<(ToolChoice, Option<String>), AppError> {
    let Some(value) = value else {
        return Ok((ToolChoice::Auto, None));
    };
    if let Some(choice) = value.as_str() {
        return match choice {
            "auto" => Ok((ToolChoice::Auto, None)),
            "none" => Ok((ToolChoice::None, None)),
            "required" => Ok((ToolChoice::Required, None)),
            _ => Err(ProtocolError::new(
                "Invalid tool_choice",
                400,
                "invalid_request",
            )),
        };
    }
    let forced = value
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProtocolError::new("Invalid tool_choice", 400, "invalid_request"))?;
    if tools.iter().all(|tool| tool.function.name != forced) {
        return Err(ProtocolError::new(
            "Requested tool is unavailable",
            400,
            "invalid_request",
        ));
    }
    Ok((ToolChoice::Required, Some(forced)))
}

fn normalize_messages(
    model: &Model,
    messages: Vec<Message>,
) -> Result<(Vec<Message>, Vec<ImageAttachment>), AppError> {
    let mut images = Vec::new();
    let normalized = messages
        .into_iter()
        .enumerate()
        .map(|(message_index, mut message)| {
            let Some(content) = message.content.take() else {
                return Ok(message);
            };
            if let Some(text) = content.as_str() {
                message.content = Some(Value::String(text.to_owned()));
                return Ok(message);
            }
            let parts = content.as_array().ok_or_else(|| {
                ProtocolError::new("Invalid message content", 400, "unsupported_content")
            })?;
            let mut text_parts = Vec::new();
            for (part_index, part) in parts.iter().enumerate() {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => text_parts.push(
                        part.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    ),
                    Some("image_url") => {
                        if !model.images {
                            return Err(ProtocolError::new(
                                "OpenCode does not declare image input for this model",
                                400,
                                "unsupported_content",
                            ));
                        }
                        let url = part
                            .get("image_url")
                            .and_then(|value| value.get("url"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ProtocolError::new(
                                    "Images must be PNG, JPEG, WebP or GIF base64 data URLs",
                                    400,
                                    "unsupported_content",
                                )
                            })?;
                        let (mime, _) = parse_data_url(url).ok_or_else(|| {
                            ProtocolError::new(
                                "Images must be PNG, JPEG, WebP or GIF base64 data URLs",
                                400,
                                "unsupported_content",
                            )
                        })?;
                        let extension = mime.split('/').nth(1).unwrap_or("bin");
                        let filename = format!(
                            "message-{}-image-{}.{}",
                            message_index + 1,
                            part_index + 1,
                            extension
                        );
                        images.push(ImageAttachment {
                            kind: "file".into(),
                            mime: mime.to_owned(),
                            url: url.to_owned(),
                            filename: filename.clone(),
                        });
                        text_parts.push(format!("[Attached image: {filename}]"));
                    }
                    _ => {
                        return Err(ProtocolError::new(
                            "Unsupported message content type",
                            400,
                            "unsupported_content",
                        ));
                    }
                }
            }
            message.content = Some(Value::String(text_parts.join("\n")));
            Ok(message)
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    Ok((normalized, images))
}

fn parse_data_url(url: &str) -> Option<(&str, Vec<u8>)> {
    let (header, payload) = url.split_once(',')?;
    let mime = header.strip_prefix("data:")?.strip_suffix(";base64")?;
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return None;
    }
    Some((
        mime,
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .ok()?,
    ))
}

fn build_system_prompt(
    tools: &[Tool],
    choice: &ToolChoice,
    forced: Option<&str>,
    parallel: bool,
) -> String {
    let tools_json = serde_json::to_string(tools).unwrap_or_else(|_| "[]".into());
    let names = tools
        .iter()
        .map(|tool| tool.function.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let rule = match (choice, forced) {
        (ToolChoice::None, _) => "calls MUST be empty.".to_owned(),
        (_, Some(name)) => format!("Call ONLY {name}."),
        (ToolChoice::Required, _) => "Return at least one tool call.".to_owned(),
        _ => "Call tools only when needed.".to_owned(),
    };
    format!(
        "You decide the next response or action for WorkBuddy, the external assistant. WorkBuddy alone executes actions. Return exactly one JSON object, no Markdown fences: {{\"content\":\"text\",\"calls\":[{{\"name\":\"tool\",\"arguments\":{{}}}}]}}. Calls are proposals, not completed actions.\nHard constraints:\n- Choose actions ONLY from the external tools supplied in THIS request. The only permitted values for \"name\" are exactly: [{names}]. Copy each name character for character, including capitalization.\n- Never call a native OpenCode tool. Never run a local command, read or write a local file, or search the web yourself. Do not substitute a native tool with a similar name.\n- If no supplied tool can perform the requested action, explain the limitation instead of calling anything.\nAvailable external tools: {tools_json}\n{rule} {}",
        if parallel {
            ""
        } else {
            "Return at most one tool call."
        }
    )
}

pub fn decode_envelope(
    text: &str,
    request: &PreparedRequest,
) -> Result<AssistantMessage, AppError> {
    let trimmed = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let mut value: Value = serde_json::from_str(trimmed).map_err(|_| {
        ProtocolError::new(
            "Model did not return a valid bridge response; no tool was executed",
            502,
            "invalid_model_output",
        )
    })?;
    let object = value.as_object_mut().ok_or_else(|| {
        ProtocolError::new(
            "Invalid model response envelope",
            502,
            "invalid_model_output",
        )
    })?;
    if object.contains_key("calls") && object.contains_key("tool_calls") {
        return Err(ProtocolError::new(
            "Ambiguous tool call fields",
            502,
            "invalid_tool_call",
        ));
    }
    if !object.contains_key("calls") {
        if let Some(calls) = object.remove("tool_calls") {
            object.insert("calls".into(), calls);
        }
    }
    if let Some(calls) = object.get_mut("calls") {
        if let Some(encoded) = calls.as_str() {
            if let Ok(decoded) = serde_json::from_str::<Value>(encoded) {
                *calls = decoded;
            }
        }
    }
    let content = object
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let calls = object
        .get("calls")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProtocolError::new(
                "Invalid model response envelope",
                502,
                "invalid_model_output",
            )
        })?;
    if (request.choice == ToolChoice::None || request.tools.is_empty()) && !calls.is_empty() {
        return Err(ProtocolError::new(
            "Model violated tool_choice:none",
            502,
            "invalid_tool_call",
        ));
    }
    if (request.choice == ToolChoice::Required || request.forced_tool.is_some()) && calls.is_empty()
    {
        return Err(ProtocolError::new(
            "Model omitted required tool",
            502,
            "invalid_tool_call",
        ));
    }
    if !request.parallel && calls.len() > 1 {
        return Err(ProtocolError::new(
            "Model returned multiple tools when disabled",
            502,
            "invalid_tool_call",
        ));
    }
    let mut tool_calls = Vec::new();
    for call in calls {
        // Accept both the flat `{name, arguments}` shape and the nested
        // OpenAI shape `{type:"function", function:{name, arguments}}`. The
        // whitelist check below applies to either, so this cannot widen access.
        let source = match call.get("function").filter(|value| value.is_object()) {
            Some(nested) => nested,
            None => call,
        };
        let name = source
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::new("Invalid tool call", 502, "invalid_tool_call"))?;
        if request
            .forced_tool
            .as_deref()
            .is_some_and(|forced| forced != name)
            || request.tools.iter().all(|tool| tool.function.name != name)
        {
            return Err(ProtocolError::new(
                format!("Invalid or unlisted tool call: {name}"),
                502,
                "invalid_tool_call",
            ));
        }
        let arguments = source
            .get("arguments")
            .cloned()
            .ok_or_else(|| ProtocolError::new("Invalid tool call", 502, "invalid_tool_call"))?;
        // OpenAI-style calls carry `arguments` as a JSON string; parse it so
        // both shapes are validated as an object below.
        let arguments = match arguments {
            Value::String(encoded) => serde_json::from_str::<Value>(&encoded).map_err(|_| {
                ProtocolError::new(
                    "Tool arguments are not valid JSON",
                    502,
                    "invalid_tool_call",
                )
            })?,
            other => other,
        };
        if !arguments.is_object() {
            return Err(ProtocolError::new(
                "Tool arguments must be an object",
                502,
                "invalid_tool_call",
            ));
        }
        tool_calls.push(AssistantToolCall {
            id: format!("call_{}", Uuid::new_v4().simple()),
            kind: "function".into(),
            function: AssistantFunction {
                name: name.into(),
                arguments: serde_json::to_string(&arguments)?,
            },
        });
    }
    Ok(AssistantMessage {
        role: "assistant".into(),
        content: if content.is_empty() && !tool_calls.is_empty() {
            None
        } else {
            Some(content)
        },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
    })
}

pub fn completion(
    model: &str,
    message: AssistantMessage,
    tokens: Option<OpenCodeTokens>,
) -> CompletionResponse {
    let cache_read = tokens
        .as_ref()
        .and_then(|value| value.cache.as_ref())
        .and_then(|cache| cache.read)
        .unwrap_or(0);
    let cache_write = tokens
        .as_ref()
        .and_then(|value| value.cache.as_ref())
        .and_then(|cache| cache.write)
        .unwrap_or(0);
    let input =
        tokens.as_ref().and_then(|value| value.input).unwrap_or(0) + cache_read + cache_write;
    let reasoning = tokens
        .as_ref()
        .and_then(|value| value.reasoning)
        .unwrap_or(0);
    let output = tokens.as_ref().and_then(|value| value.output).unwrap_or(0) + reasoning;
    CompletionResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
        object: "chat.completion".into(),
        created: unix_seconds(),
        model: model.into(),
        choices: vec![CompletionChoice {
            index: 0,
            finish_reason: if message.tool_calls.is_some() {
                "tool_calls"
            } else {
                "stop"
            }
            .into(),
            message,
        }],
        usage: if input + output == 0 {
            None
        } else {
            Some(Usage {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: input + output,
                prompt_tokens_details: if cache_read > 0 {
                    Some(PromptTokenDetails {
                        cached_tokens: cache_read,
                    })
                } else {
                    None
                },
                completion_tokens_details: if reasoning > 0 {
                    Some(CompletionTokenDetails {
                        reasoning_tokens: reasoning,
                    })
                } else {
                    None
                },
            })
        },
    }
}

pub fn sse_body(result: &CompletionResponse, include_usage: bool) -> String {
    let choice = &result.choices[0];
    let base = serde_json::json!({"id":result.id,"object":"chat.completion.chunk","created":result.created,"model":result.model});
    let mut lines = Vec::new();
    lines.push(format!("data: {}\n\n", serde_json::json!({"id":result.id,"object":"chat.completion.chunk","created":result.created,"model":result.model,"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]})));
    let delta = if let Some(tool_calls) = &choice.message.tool_calls {
        serde_json::json!({"tool_calls":tool_calls})
    } else {
        serde_json::json!({"content":choice.message.content.clone().unwrap_or_default()})
    };
    lines.push(format!("data: {}\n\n", serde_json::json!({"id":base["id"],"object":base["object"],"created":base["created"],"model":base["model"],"choices":[{"index":0,"delta":delta,"finish_reason":null}]})));
    lines.push(format!("data: {}\n\n", serde_json::json!({"id":base["id"],"object":base["object"],"created":base["created"],"model":base["model"],"choices":[{"index":0,"delta":{},"finish_reason":choice.finish_reason}]})));
    if include_usage {
        if let Some(usage) = &result.usage {
            lines.push(format!("data: {}\n\n", serde_json::json!({"id":base["id"],"object":base["object"],"created":base["created"],"model":base["model"],"choices":[],"usage":usage})));
        }
    }
    lines.push("data: [DONE]\n\n".into());
    lines.join("")
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Model, ModelStatus};
    use std::collections::HashMap;
    fn model(chat_only: bool) -> Model {
        Model {
            id: "opencode/test".into(),
            name: "Test".into(),
            context: Some(128000),
            input: Some(128000),
            output: Some(4096),
            images: true,
            toolcall: !chat_only,
            reasoning: true,
            chat_only,
            status: if chat_only {
                ModelStatus::ChatOnly
            } else {
                ModelStatus::Available
            },
            timing: None,
            variants: HashMap::new(),
            category: None,
        }
    }
    fn request(tools: Option<Vec<Tool>>) -> ChatRequest {
        ChatRequest {
            model: "Solstice · Test".into(),
            messages: vec![Message {
                role: "user".into(),
                content: Some(Value::String("hello".into())),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            tools,
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning_effort: None,
            reasoning: None,
            n: None,
            stream: None,
            stream_options: None,
        }
    }
    fn tool(name: &str) -> Tool {
        Tool {
            kind: "function".into(),
            function: FunctionTool {
                name: name.into(),
                description: None,
                parameters: Some(serde_json::json!({"type":"object"})),
            },
        }
    }
    fn assert_protocol_error<T: std::fmt::Debug>(
        result: Result<T, AppError>,
        code: &str,
        status: u16,
    ) {
        let error = result.expect_err("expected a protocol error");
        assert_eq!(error.code(), code);
        assert_eq!(error.status_code(), status);
    }
    #[test]
    fn prepares_client_visible_model() {
        let prepared = prepare(request(None), &[model(false)]).unwrap();
        assert_eq!(prepared.model.id, "opencode/test");
    }
    #[test]
    fn rejects_tools_for_chat_only() {
        let mut body = request(Some(vec![]));
        body.tool_choice = Some(Value::String("required".into()));
        assert!(prepare(body, &[model(true)]).is_err());
    }
    #[test]
    fn decodes_and_validates_envelope() {
        let prepared = prepare(request(None), &[model(false)]).unwrap();
        let message = decode_envelope(r#"{"content":"ok","calls":[]}"#, &prepared).unwrap();
        assert_eq!(message.content.as_deref(), Some("ok"));
    }
    #[test]
    fn accepts_nested_openai_style_call_with_string_arguments() {
        let tools = vec![tool("Read")];
        let prepared = prepare(request(Some(tools)), &[model(false)]).unwrap();
        let message = decode_envelope(
            r#"{"content":"","calls":[{"type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"/x.txt\"}"}}]}"#,
            &prepared,
        )
        .unwrap();
        let calls = message.tool_calls.unwrap();
        assert_eq!(calls[0].function.name, "Read");
        assert!(calls[0].function.arguments.contains("/x.txt"));
    }

    #[test]
    fn rejects_unlisted_call() {
        let mut body = request(Some(vec![tool("Read")]));
        body.tool_choice = Some(serde_json::json!({"type":"function","function":{"name":"Read"}}));
        let prepared = prepare(body, &[model(false)]).unwrap();
        assert!(
            decode_envelope(
                r#"{"content":"","calls":[{"name":"Write","arguments":{}}]}"#,
                &prepared
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_malformed_or_ambiguous_envelopes_with_stable_codes() {
        let prepared = prepare(request(None), &[model(false)]).unwrap();
        for text in [
            "not json",
            "[]",
            r#"{"content":"missing calls"}"#,
            r#"{"content":"bad calls","calls":{}}"#,
        ] {
            assert_protocol_error(
                decode_envelope(text, &prepared),
                "invalid_model_output",
                502,
            );
        }
        assert_protocol_error(
            decode_envelope(r#"{"calls":[],"tool_calls":[]}"#, &prepared),
            "invalid_tool_call",
            502,
        );
    }

    #[test]
    fn enforces_tool_choice_and_parallel_call_constraints() {
        let tools = vec![tool("Read"), tool("Write")];

        let mut body = request(Some(tools.clone()));
        body.tool_choice = Some(Value::String("none".into()));
        let prepared = prepare(body, &[model(false)]).unwrap();
        assert_eq!(prepared.choice, ToolChoice::None);
        assert_protocol_error(
            decode_envelope(
                r#"{"content":"","calls":[{"name":"Read","arguments":{}}]}"#,
                &prepared,
            ),
            "invalid_tool_call",
            502,
        );

        let mut body = request(Some(tools.clone()));
        body.tool_choice = Some(Value::String("required".into()));
        let prepared = prepare(body, &[model(false)]).unwrap();
        assert_eq!(prepared.choice, ToolChoice::Required);
        assert_protocol_error(
            decode_envelope(r#"{"content":"no action","calls":[]}"#, &prepared),
            "invalid_tool_call",
            502,
        );

        let mut body = request(Some(tools));
        body.parallel_tool_calls = Some(false);
        let prepared = prepare(body, &[model(false)]).unwrap();
        assert_protocol_error(
            decode_envelope(
                r#"{"content":"","calls":[{"name":"Read","arguments":{}},{"name":"Write","arguments":{}}]}"#,
                &prepared,
            ),
            "invalid_tool_call",
            502,
        );
    }

    #[test]
    fn validates_forced_tool_and_json_object_arguments() {
        let mut body = request(Some(vec![tool("Read"), tool("Write")]));
        body.tool_choice = Some(serde_json::json!({"type":"function","function":{"name":"Read"}}));
        let prepared = prepare(body, &[model(false)]).unwrap();
        assert_eq!(prepared.forced_tool.as_deref(), Some("Read"));

        assert_protocol_error(
            decode_envelope(
                r#"{"content":"","calls":[{"name":"Write","arguments":{}}]}"#,
                &prepared,
            ),
            "invalid_tool_call",
            502,
        );
        for arguments in ["[]", "null", "\"not json\""] {
            let text =
                format!(r#"{{"content":"","calls":[{{"name":"Read","arguments":{arguments}}}]}}"#);
            assert_protocol_error(decode_envelope(&text, &prepared), "invalid_tool_call", 502);
        }

        let message = decode_envelope(
            r#"{"calls":"[{\"name\":\"Read\",\"arguments\":{\"file_path\":\"/tmp/a\"}}]"}"#,
            &prepared,
        )
        .unwrap();
        assert_eq!(message.content, None);
        let call = &message.tool_calls.as_ref().unwrap()[0];
        assert!(call.id.starts_with("call_"));
        assert_eq!(call.kind, "function");
        assert_eq!(call.function.name, "Read");
        assert_eq!(
            serde_json::from_str::<Value>(&call.function.arguments).unwrap()["file_path"],
            "/tmp/a"
        );
    }

    #[test]
    fn parse_tool_choice_maps_supported_values_and_rejects_invalid_value() {
        let tools = vec![tool("Read")];
        assert_eq!(
            parse_tool_choice(None, &tools).unwrap(),
            (ToolChoice::Auto, None)
        );
        assert_eq!(
            parse_tool_choice(Some(&Value::String("auto".into())), &tools).unwrap(),
            (ToolChoice::Auto, None)
        );
        assert_eq!(
            parse_tool_choice(Some(&Value::String("none".into())), &tools).unwrap(),
            (ToolChoice::None, None)
        );
        assert_eq!(
            parse_tool_choice(Some(&Value::String("required".into())), &tools).unwrap(),
            (ToolChoice::Required, None)
        );
        assert_eq!(
            parse_tool_choice(
                Some(&serde_json::json!({"type":"function","function":{"name":"Read"}})),
                &tools
            )
            .unwrap(),
            (ToolChoice::Required, Some("Read".into()))
        );
        assert_protocol_error(
            parse_tool_choice(Some(&Value::String("invalid".into())), &tools),
            "invalid_request",
            400,
        );
    }
    #[test]
    fn serializes_sse_with_done_and_usage() {
        let message = AssistantMessage {
            role: "assistant".into(),
            content: Some("ok".into()),
            tool_calls: None,
        };
        let result = completion(
            "opencode/test",
            message,
            Some(OpenCodeTokens {
                input: Some(2),
                output: Some(3),
                reasoning: Some(1),
                cache: None,
            }),
        );
        let body = sse_body(&result, true);
        assert!(body.contains("data: [DONE]"));
        assert!(body.contains("prompt_tokens"));
    }

    #[test]
    fn validates_inline_image() {
        let mut body = request(None);
        body.messages[0].content = Some(
            serde_json::json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}]),
        );
        assert!(prepare(body, &[model(false)]).is_ok());
    }

    #[test]
    fn preserves_external_tool_result_for_followup_request() {
        let mut body = request(Some(vec![tool("Read")]));
        body.messages = vec![
            Message {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![serde_json::json!({
                    "id":"call_external_1",
                    "type":"function",
                    "function":{"name":"Read","arguments":r#"{"file_path":"README.md"}"#}
                })]),
                tool_call_id: None,
                name: None,
            },
            Message {
                role: "tool".into(),
                content: Some(Value::String("# Solstice".into())),
                tool_calls: None,
                tool_call_id: Some("call_external_1".into()),
                name: Some("Read".into()),
            },
            Message {
                role: "user".into(),
                content: Some(Value::String("Summarize that file.".into())),
                tool_calls: None,
                tool_call_id: None,
                name: None,
            },
        ];

        let prepared = prepare(body, &[model(false)]).unwrap();
        let serialized = serde_json::to_value(&prepared.messages).unwrap();
        assert_eq!(serialized[0]["tool_calls"][0]["id"], "call_external_1");
        assert_eq!(serialized[1]["role"], "tool");
        assert_eq!(serialized[1]["tool_call_id"], "call_external_1");
        assert_eq!(serialized[1]["content"], "# Solstice");
        assert_eq!(serialized[2]["content"], "Summarize that file.");
    }
}
