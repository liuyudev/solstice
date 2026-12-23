use crate::models::{Model, ModelStatus};
use serde::Deserialize;
use std::{collections::HashMap, fs, path::Path};

#[derive(Debug, Deserialize)]
pub struct ProviderCatalog {
    #[serde(default)]
    pub all: Vec<Provider>,
}
#[derive(Debug, Deserialize)]
pub struct Provider {
    pub id: String,
    pub models: HashMap<String, CatalogModel>,
}
#[derive(Debug, Deserialize)]
pub struct CatalogModel {
    pub name: Option<String>,
    pub status: Option<String>,
    pub cost: Option<Cost>,
    pub capabilities: Option<Capabilities>,
    pub limit: Option<Limits>,
    #[serde(default)]
    pub variants: HashMap<String, VariantInfo>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariantInfo {
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}
#[derive(Debug, Deserialize)]
pub struct Cost {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache: Option<CacheCost>,
}
#[derive(Debug, Deserialize)]
pub struct CacheCost {
    pub read: Option<f64>,
    pub write: Option<f64>,
}
#[derive(Debug, Deserialize)]
pub struct Capabilities {
    pub output: Option<OutputCapabilities>,
    pub input: Option<InputCapabilities>,
    pub toolcall: Option<bool>,
    pub reasoning: Option<bool>,
}
#[derive(Debug, Deserialize)]
pub struct OutputCapabilities {
    pub text: Option<bool>,
}
#[derive(Debug, Deserialize)]
pub struct InputCapabilities {
    pub image: Option<bool>,
}
#[derive(Debug, Deserialize)]
pub struct Limits {
    pub context: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
}

pub fn free_models(catalog: &ProviderCatalog) -> Vec<Model> {
    let Some(provider) = catalog
        .all
        .iter()
        .find(|provider| provider.id == "opencode" || provider.id == "opencode-free")
    else {
        return vec![];
    };
    let mut result = provider
        .models
        .iter()
        .filter_map(|(id, item)| {
            let cost = item.cost.as_ref()?;
            if cost.input.unwrap_or(1.0) != 0.0
                || cost.output.unwrap_or(1.0) != 0.0
                || cost.cache.as_ref().and_then(|x| x.read).unwrap_or(1.0) != 0.0
                || cost.cache.as_ref().and_then(|x| x.write).unwrap_or(1.0) != 0.0
            {
                return None;
            }
            if item.status.as_deref() == Some("deprecated")
                || item
                    .capabilities
                    .as_ref()
                    .and_then(|x| x.output.as_ref())
                    .and_then(|x| x.text)
                    == Some(false)
            {
                return None;
            }
            let caps = item.capabilities.as_ref();
            let limits = item.limit.as_ref();
            let variants = item
                .variants
                .iter()
                .filter_map(|(variant, options)| {
                    if options.disabled {
                        return None;
                    }
                    options
                        .reasoning_effort
                        .as_ref()
                        .map(|effort| (effort.clone(), variant.clone()))
                })
                .collect::<HashMap<_, _>>();
            Some(Model {
                id: format!("opencode/{id}"),
                name: item.name.clone().unwrap_or_else(|| id.clone()),
                context: limits.and_then(|x| x.context),
                input: limits.and_then(|x| x.input),
                output: limits.and_then(|x| x.output),
                images: caps
                    .and_then(|x| x.input.as_ref())
                    .and_then(|x| x.image)
                    .unwrap_or(false),
                toolcall: caps.and_then(|x| x.toolcall).unwrap_or(false),
                reasoning: caps.and_then(|x| x.reasoning).unwrap_or(false),
                chat_only: false,
                status: ModelStatus::Pending,
                timing: Some("尚未检测".into()),
                variants,
                category: None,
            })
        })
        .collect::<Vec<_>>();
    result.sort_by(|a, b| a.id.cmp(&b.id));
    result
}

pub fn load_catalog(path: &Path) -> Result<Vec<Model>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let catalog: ProviderCatalog = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(free_models(&catalog))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_by_price_and_status() {
        let catalog: ProviderCatalog = serde_json::from_value(serde_json::json!({"all":[{"id":"opencode","models":{"free":{"name":"Free","cost":{"input":0,"output":0,"cache":{"read":0,"write":0}},"capabilities":{"output":{"text":true}}},"named-free":{"name":"Named","cost":{"input":1,"output":0,"cache":{"read":0,"write":0}}},"old":{"name":"Old","status":"deprecated","cost":{"input":0,"output":0,"cache":{"read":0,"write":0}}}}}]})).unwrap();
        let models = free_models(&catalog);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "opencode/free");
        assert_eq!(models[0].status, ModelStatus::Pending);
        assert_eq!(models[0].timing.as_deref(), Some("尚未检测"));
    }

    #[test]
    fn parses_v1_provider_response_shape() {
        let catalog: ProviderCatalog = serde_json::from_value(serde_json::json!({
            "all": [{
                "id": "opencode",
                "models": {
                    "free": {
                        "name": "Free",
                        "status": "active",
                        "cost": {"input": 0, "output": 0, "cache": {"read": 0, "write": 0}},
                        "capabilities": {"output": {"text": true}, "toolcall": true},
                        "limit": {"context": 100000}
                    }
                }
            }],
            "default": {},
            "connected": []
        }))
        .unwrap();
        let models = free_models(&catalog);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "opencode/free");
    }
}
