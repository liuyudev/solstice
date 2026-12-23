use crate::{
    app::atomic_write,
    error::AppError,
    models::{Model, Target},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub const OWNER_FIELD: &str = "solsticeOwner";
pub const OWNER: &str = "solstice-v1";
const LEGACY_OWNERS: [&str; 2] = ["solstice-v1", "oc-ferry-v1"];
const LEGACY_OWNER_FIELDS: [&str; 2] = ["ocFerryOwner", "buddyBridgeOwner"];
const LOCK_STALE_MS: u128 = 5 * 60 * 1000;

fn owned(value: &Value) -> bool {
    LEGACY_OWNER_FIELDS.iter().any(|field| {
        value
            .get(*field)
            .and_then(Value::as_str)
            .map(|owner| LEGACY_OWNERS.contains(&owner))
            .unwrap_or(false)
    }) || value
        .get(OWNER_FIELD)
        .and_then(Value::as_str)
        .map(|owner| LEGACY_OWNERS.contains(&owner))
        .unwrap_or(false)
}

fn client_id(model: &Model) -> String {
    format!("Solstice · {}", model.name)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("models.json");
    path.with_file_name(format!("{name}.{suffix}"))
}

pub fn merge_workbuddy(
    document: &Value,
    models: &[Model],
    endpoint: &str,
    key: &str,
) -> Result<Value, AppError> {
    let list = if let Some(array) = document.as_array() {
        array.clone()
    } else {
        document
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| AppError::Message("无法识别 WorkBuddy models.json 格式".into()))?
    };
    let kept: Vec<Value> = list.iter().filter(|item| !owned(item)).cloned().collect();
    let conflicts: std::collections::HashSet<String> = kept
        .iter()
        .filter_map(|x| x.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut combined = kept;
    for model in models {
        let id = client_id(model);
        if conflicts.contains(&model.id) || conflicts.contains(&id) {
            continue;
        }
        let mut entry = serde_json::json!({
            "id": id,
            "name": id,
            "vendor": "Custom",
            "url": endpoint,
            "apiKey": key,
            "supportsToolCall": !model.chat_only,
            "supportsImages": model.images,
            "supportsReasoning": model.reasoning,
            OWNER_FIELD: OWNER
        });
        if let Some(v) = model.input.or(model.context) {
            entry["maxInputTokens"] = v.into();
        }
        if let Some(v) = model.output {
            entry["maxOutputTokens"] = v.into();
        }
        combined.push(entry);
    }
    if document.is_array() {
        Ok(Value::Array(combined))
    } else {
        let mut object = document.clone();
        object["models"] = Value::Array(combined.clone());
        if let Some(available) = object
            .get_mut("availableModels")
            .and_then(Value::as_array_mut)
        {
            let old_owned: std::collections::HashSet<String> = list
                .iter()
                .filter(|item| owned(item) && !combined.iter().any(|kept| kept == *item))
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            available.retain(|id| {
                id.as_str()
                    .map(|id| !old_owned.contains(id))
                    .unwrap_or(true)
            });
            for item in combined.iter().filter(|item| owned(item)) {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    if !available.iter().any(|value| value.as_str() == Some(id)) {
                        available.push(Value::String(id.to_owned()));
                    }
                }
            }
        }
        Ok(object)
    }
}

pub fn sync_workbuddy(
    path: &Path,
    models: &[Model],
    endpoint: &str,
    key: &str,
) -> Result<(bool, usize), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_file = sidecar(path, "solstice.lock");
    if let Ok(metadata) = fs::metadata(&lock_file) {
        let stale = metadata
            .modified()
            .ok()
            .and_then(|time| SystemTime::now().duration_since(time).ok())
            .map(|age| age.as_millis() > LOCK_STALE_MS)
            .unwrap_or(false);
        if stale {
            let _ = fs::remove_file(&lock_file);
        }
    }
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_file)
        .map_err(|_| AppError::Message("WorkBuddy 配置正在被另一个写入任务占用".into()))?;
    drop(lock);

    let result = (|| {
        let old = fs::read_to_string(path).unwrap_or_else(|_| "[]".into());
        let document: Value = serde_json::from_str(&old)?;
        let next = merge_workbuddy(&document, models, endpoint, key)?;
        let count = next
            .get("models")
            .and_then(Value::as_array)
            .or_else(|| next.as_array())
            .map(|x| x.iter().filter(|v| owned(v)).count())
            .unwrap_or(0);
        let serialized = serde_json::to_string_pretty(&next)? + "\n";
        if serialized == old {
            return Ok((false, count));
        }
        let current = fs::read_to_string(path).unwrap_or_else(|_| "[]".into());
        if current != old {
            return Err(AppError::Message(
                "WorkBuddy 配置在写入期间被修改，请重试".into(),
            ));
        }
        if path.exists() {
            let backup = sidecar(path, &format!("solstice-{}.bak", unix_ms()));
            fs::write(backup, &old)?;
            prune_backups(path, 5)?;
        }
        atomic_write(path, &serialized)?;
        Ok((true, count))
    })();

    let _ = fs::remove_file(&lock_file);
    result
}

fn prune_backups(path: &Path, keep: usize) -> Result<(), AppError> {
    let Some(directory) = path.parent() else {
        return Ok(());
    };
    let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
        return Ok(());
    };
    let prefix = format!("{name}.solstice-");
    let mut backups = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name.starts_with(&prefix) && file_name.ends_with(".bak") {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    backups.sort();
    let excess = backups.len().saturating_sub(keep);
    for backup in backups.into_iter().take(excess) {
        let _ = fs::remove_file(backup);
    }
    Ok(())
}

pub fn target_label(target: &Target) -> &'static str {
    match target {
        Target::Workbuddy => "WorkBuddy",
        Target::Dsh => "DSH",
    }
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Model {
        Model {
            id: "opencode/test".into(),
            name: "Test".into(),
            context: None,
            input: None,
            output: None,
            images: false,
            toolcall: true,
            reasoning: false,
            chat_only: false,
            status: crate::models::ModelStatus::Available,
            timing: None,
            variants: std::collections::HashMap::new(),
            category: None,
        }
    }

    #[test]
    fn preserves_user_entries_and_replaces_owned() {
        let value = serde_json::json!([
            {"id": "mine"},
            {"id": "old", "ocFerryOwner": "oc-ferry-v1"}
        ]);
        let merged = merge_workbuddy(
            &value,
            &[model()],
            "http://127.0.0.1:41980/v1/chat/completions",
            "secret",
        )
        .unwrap();
        let list = merged.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|x| x["id"] == "mine"));
        assert!(list.iter().any(|x| x["id"] == "Solstice · Test"));
    }

    #[test]
    fn sidecar_names_keep_the_original_extension() {
        let lock = sidecar(Path::new("models.json"), "solstice.lock");
        assert_eq!(
            lock.file_name().and_then(|value| value.to_str()),
            Some("models.json.solstice.lock")
        );
    }

    #[test]
    fn maintains_available_models_for_object_documents() {
        let value = serde_json::json!({
            "models": [{"id": "mine"}],
            "availableModels": ["mine", "OC · Old"]
        });
        let merged = merge_workbuddy(&value, &[model()], "url", "key").unwrap();
        let ids = merged["availableModels"].as_array().unwrap();
        assert!(ids.iter().any(|id| id == "mine"));
        assert!(ids.iter().any(|id| id == "Solstice · Test"));
    }
}
