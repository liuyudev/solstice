use crate::{app::atomic_write, error::AppError, models::Model};
use serde_yaml::{Mapping, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

const ENTRY_ID: &str = "llm-pi-ai";
const PROVIDER_ID: &str = "solstice";
const LEGACY_PROVIDER_ID: &str = "oc-ferry";

pub fn dsh_home() -> PathBuf {
    std::env::var_os("DSH_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".dsh")
        })
}

pub fn profiles(home: &Path) -> Vec<PathBuf> {
    let root = home.join("profiles");
    let Ok(entries) = fs::read_dir(root) else {
        return vec![];
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let p = entry.path();
            if p.is_dir() && p.join("package.json").is_file() {
                Some(p.join("cordis.patch.yml"))
            } else {
                None
            }
        })
        .collect()
}

fn provider(models: &[Model], endpoint: &str, key: &str) -> Value {
    let mut map = Mapping::new();
    map.insert(
        Value::String("displayName".into()),
        Value::String("Solstice".into()),
    );
    map.insert(
        Value::String("api".into()),
        Value::String("openai-completions".into()),
    );
    map.insert(
        Value::String("baseURL".into()),
        Value::String(endpoint.into()),
    );
    let mut headers = Mapping::new();
    headers.insert(
        Value::String("Authorization".into()),
        Value::String(format!("Bearer {key}")),
    );
    map.insert(Value::String("headers".into()), Value::Mapping(headers));
    let list = models
        .iter()
        .map(|m| {
            let mut x = Mapping::new();
            x.insert(Value::String("id".into()), Value::String(m.id.clone()));
            x.insert(
                Value::String("name".into()),
                Value::String(format!(
                    "Solstice · {}{}",
                    m.name,
                    if m.chat_only { "（仅对话）" } else { "" }
                )),
            );
            x.insert(
                Value::String("input".into()),
                if m.images {
                    Value::Sequence(vec![
                        Value::String("text".into()),
                        Value::String("image".into()),
                    ])
                } else {
                    Value::Sequence(vec![Value::String("text".into())])
                },
            );
            x.insert(
                Value::String("contextWindow".into()),
                Value::Number((m.context.or(m.input).unwrap_or(262144) as i64).into()),
            );
            x.insert(
                Value::String("maxTokens".into()),
                Value::Number((m.output.unwrap_or(32768) as i64).into()),
            );
            Value::Mapping(x)
        })
        .collect();
    map.insert(Value::String("models".into()), Value::Sequence(list));
    Value::Mapping(map)
}

pub fn render(old: &str, models: &[Model], endpoint: &str, key: &str) -> Result<String, AppError> {
    let mut root: Value = if old.trim().is_empty() {
        Value::Sequence(vec![])
    } else {
        serde_yaml::from_str(old)
            .map_err(|e| AppError::Message(format!("DSH YAML 无法解析: {e}")))?
    };
    let seq = root
        .as_sequence_mut()
        .ok_or_else(|| AppError::Message("DSH patch 顶层必须是数组".into()))?;
    let mut found = false;
    for item in seq.iter_mut() {
        if item.get("id").and_then(Value::as_str) == Some(ENTRY_ID) {
            found = true;
            let map = item.as_mapping_mut().unwrap();
            let config = map
                .entry(Value::String("config".into()))
                .or_insert_with(|| Value::Mapping(Mapping::new()));
            let cm = config.as_mapping_mut().unwrap();
            let providers = cm
                .entry(Value::String("providers".into()))
                .or_insert_with(|| Value::Mapping(Mapping::new()));
            let pm = providers.as_mapping_mut().unwrap();
            // Removing the legacy provider as part of the first Solstice write
            // prevents two providers from pointing at the same local endpoint.
            pm.remove(Value::String(LEGACY_PROVIDER_ID.into()));
            if models.is_empty() {
                pm.remove(Value::String(PROVIDER_ID.into()));
            } else {
                pm.insert(
                    Value::String(PROVIDER_ID.into()),
                    provider(models, endpoint, key),
                );
            }
        }
    }
    if !found && !models.is_empty() {
        let mut item = Mapping::new();
        item.insert(Value::String("id".into()), Value::String(ENTRY_ID.into()));
        item.insert(
            Value::String("name".into()),
            Value::String("@deepseek-ai/dsh-llm-pi-ai".into()),
        );
        let mut config = Mapping::new();
        let mut providers = Mapping::new();
        providers.insert(
            Value::String(PROVIDER_ID.into()),
            provider(models, endpoint, key),
        );
        config.insert(Value::String("providers".into()), Value::Mapping(providers));
        item.insert(Value::String("config".into()), Value::Mapping(config));
        seq.push(Value::Mapping(item));
    }
    Ok(serde_yaml::to_string(&root).map_err(|e| AppError::Message(e.to_string()))?)
}

pub fn sync(
    profiles: &[PathBuf],
    models: &[Model],
    endpoint: &str,
    key: &str,
) -> Result<usize, AppError> {
    let mut count = 0;
    for path in profiles {
        let old = fs::read_to_string(path).unwrap_or_default();
        let next = render(&old, models, endpoint, key)?;
        if next != old {
            if path.exists() {
                let name = path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("cordis.patch.yml");
                fs::write(path.with_file_name(format!("{name}.solstice.bak")), &old)?;
            }
            atomic_write(path, &next)?;
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            status: crate::models::ModelStatus::Available,
            timing: None,
            variants: std::collections::HashMap::new(),
            category: None,
        }
    }

    #[test]
    fn adds_and_removes_provider() {
        let empty = render("[]\n", &[], "x", "k").unwrap();
        assert_eq!(empty.trim(), "[]");
        let added = render("[]\n", &[model()], "x", "k").unwrap();
        assert!(added.contains("solstice"));
    }

    #[test]
    fn removes_legacy_provider_without_touching_other_providers() {
        let old = "- id: llm-pi-ai\n  config:\n    providers:\n      custom:\n        displayName: Custom\n      oc-ferry:\n        displayName: OC Ferry\n";
        let next = render(old, &[model()], "x", "k").unwrap();
        assert!(next.contains("custom"));
        assert!(next.contains("solstice"));
        assert!(!next.contains("oc-ferry"));
    }
}
