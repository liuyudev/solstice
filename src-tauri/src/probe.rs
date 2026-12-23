use crate::{
    backend::BackendClient,
    error::AppError,
    models::Model,
    protocol::{Message, PreparedRequest, ToolChoice},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub model_id: String,
    pub ok: bool,
    pub chat_only: bool,
    pub category: String,
    pub message: Option<String>,
    pub duration_ms: u64,
}

struct ProbeFile {
    path: PathBuf,
    expected: String,
}

impl Drop for ProbeFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub async fn probe_model(backend: Arc<BackendClient>, model: Model) -> ProbeResult {
    let started = Instant::now();
    // `chat_only` is a cached/result flag, not catalog metadata. Explicit
    // re-probes must still exercise tool-capable models after a prior
    // chat-only verdict; only the provider's declared capability skips this
    // Read-tool probe.
    if !model.toolcall {
        return result(
            &model,
            true,
            true,
            "chat_only",
            Some("目录未声明工具能力；按仅对话发布".into()),
            started,
        );
    }
    let Some(root) = backend.probe_root() else {
        return result(
            &model,
            true,
            true,
            "chat_only",
            Some("当前 backend 未提供隔离工作目录；按仅对话发布".into()),
            started,
        );
    };
    let probe_file = match create_probe_file(root) {
        Ok(file) => file,
        Err(error) => {
            return result(
                &model,
                false,
                false,
                "error",
                Some(format!("无法创建隔离探测文件：{error}")),
                started,
            );
        }
    };
    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    let mut last: Option<ProbeResult> = None;
    for attempt in 0..2 {
        let request = make_probe_request(&model, &probe_file.path);
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return result(
                &model,
                false,
                false,
                "timeout",
                Some("Model probe timed out".into()),
                started,
            );
        }
        let outcome = timeout(remaining, backend.complete(&request)).await;
        let current = match outcome {
            Err(_) => result(
                &model,
                false,
                false,
                "timeout",
                Some("Model probe timed out".into()),
                started,
            ),
            Ok(Err(error)) => classify_error(&model, error, started),
            Ok(Ok((message, _))) => judge(&model, message, &probe_file.expected, started),
        };
        let retry = attempt == 0 && current.category == "probe_mismatch";
        if !retry {
            return current;
        }
        last = Some(current);
    }
    last.unwrap_or_else(|| {
        result(
            &model,
            false,
            false,
            "error",
            Some("probe did not run".into()),
            started,
        )
    })
}

fn create_probe_file(root: &Path) -> Result<ProbeFile, std::io::Error> {
    fs::create_dir_all(root)?;
    for _ in 0..4 {
        let path = root.join(format!(".solstice-probe-{}.txt", random_hex(12)));
        let expected = random_hex(24);
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        file.write_all(expected.as_bytes())?;
        drop(file);
        return Ok(ProbeFile {
            path: fs::canonicalize(path)?,
            expected,
        });
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not reserve a unique probe file name",
    ))
}

fn make_probe_request(model: &Model, path: &Path) -> PreparedRequest {
    PreparedRequest {
        model: model.clone(),
        messages: vec![Message {
            role: "user".into(),
            content: Some(Value::String(format!(
                "Use the native Read tool to read the file at {}. After the tool returns, reply with exactly the file contents and no other text.",
                path.display()
            ))),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }],
        tools: vec![],
        choice: ToolChoice::None,
        forced_tool: None,
        reasoning_variant: None,
        chat_only: false,
        images: vec![],
        parallel: false,
        system_prompt: "You are being probed for real runtime tool execution. Use the native Read tool exactly once for the requested file. After receiving its output, return that exact output and do not propose an external tool. Never claim success before receiving the tool result.".into(),
        probe_path: Some(path.to_string_lossy().into_owned()),
    }
}

fn judge(
    model: &Model,
    message: crate::protocol::AssistantMessage,
    expected: &str,
    started: Instant,
) -> ProbeResult {
    if message
        .content
        .as_deref()
        .is_some_and(|content| content.trim().contains(expected))
    {
        return result(
            model,
            true,
            false,
            "available",
            Some("真实工具读取探测通过".into()),
            started,
        );
    }
    result(
        model,
        false,
        false,
        "probe_mismatch",
        Some("模型未返回真实工具读取结果".into()),
        started,
    )
}

fn classify_error(model: &Model, error: AppError, started: Instant) -> ProbeResult {
    // Mirror the original categories so cache TTLs and status labels stay
    // meaningful: transient load (timeout / rate limit) is retried sooner than
    // a verdict about the model itself (offline / no access / out of quota).
    let code = error.code().to_owned();
    let message = error.to_string().to_lowercase();
    let category = if code == "timeout" || message.contains("timed out") {
        "timeout"
    } else if message.contains("rate limit")
        || message.contains("too many requests")
        || message.contains("429")
    {
        "rate_limit"
    } else if message.contains("limit reached")
        || message.contains("usage limit")
        || message.contains("quota")
        || message.contains("insufficient")
    {
        "quota"
    } else if code == "upstream_error"
        || message.contains("unauthorized")
        || message.contains("forbidden")
        || message.contains("no access")
        || message.contains("permission")
    {
        "access"
    } else {
        "error"
    };
    result(
        model,
        false,
        false,
        category,
        Some(error.to_string()),
        started,
    )
}

fn result(
    model: &Model,
    ok: bool,
    chat_only: bool,
    category: &str,
    message: Option<String>,
    started: Instant,
) -> ProbeResult {
    ProbeResult {
        model_id: model.id.clone(),
        ok,
        chat_only,
        category: category.into(),
        message,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ModelStatus;
    use crate::protocol::AssistantMessage;
    fn model() -> Model {
        Model {
            id: "opencode/a".into(),
            name: "A".into(),
            context: None,
            input: None,
            output: None,
            images: false,
            toolcall: true,
            reasoning: false,
            chat_only: false,
            status: ModelStatus::Available,
            timing: None,
            variants: std::collections::HashMap::new(),
            category: None,
        }
    }
    #[test]
    fn classifies_upstream_errors_like_the_original() {
        let cases = [
            ("Free usage limit reached. Connect a provider.", "quota"),
            ("OpenCode model error: rate limit exceeded", "rate_limit"),
            ("OpenCode model error: unauthorized", "access"),
            ("Model probe timed out", "timeout"),
        ];
        for (message, expected) in cases {
            let error = AppError::Protocol {
                message: message.into(),
                status: 502,
                code: "model_error".into(),
            };
            assert_eq!(
                classify_error(&model(), error, Instant::now()).category,
                expected
            );
        }
    }

    #[test]
    fn probe_request_contains_random_token() {
        let request = make_probe_request(&model(), &PathBuf::from("C:/probe.txt"));
        let text = request.messages[0]
            .content
            .as_ref()
            .unwrap()
            .as_str()
            .unwrap();
        assert!(text.contains("C:/probe.txt"));
    }

    #[test]
    fn judge_distinguishes_chat_only_mismatch_and_available() {
        let chat = judge(
            &model(),
            AssistantMessage {
                role: "assistant".into(),
                content: Some("I cannot access files".into()),
                tool_calls: None,
            },
            "token",
            Instant::now(),
        );
        assert!(!chat.ok);

        let available = judge(
            &model(),
            AssistantMessage {
                role: "assistant".into(),
                content: Some("probe-secret".into()),
                tool_calls: None,
            },
            "probe-secret",
            Instant::now(),
        );
        assert!(available.ok);
        assert!(!available.chat_only);
        assert_eq!(available.category, "available");
    }

    #[test]
    fn classify_error_prioritizes_specific_transient_and_access_signals() {
        let cases = [
            ("timed out while contacting upstream", "timeout"),
            ("HTTP 429 too many requests", "rate_limit"),
            ("insufficient quota for this model", "quota"),
            ("permission denied by upstream", "access"),
            ("unexpected response", "error"),
        ];
        for (message, expected) in cases {
            let error = AppError::Protocol {
                message: message.into(),
                status: 502,
                code: "model_error".into(),
            };
            assert_eq!(
                classify_error(&model(), error, Instant::now()).category,
                expected,
                "message: {message}"
            );
        }
        let error = AppError::Protocol {
            message: "backend failed".into(),
            status: 502,
            code: "timeout".into(),
        };
        assert_eq!(
            classify_error(&model(), error, Instant::now()).category,
            "timeout"
        );
    }
}
