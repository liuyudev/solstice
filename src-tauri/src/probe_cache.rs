use crate::{app::atomic_write, error::AppError, models::Model};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: u32 = 1;
const OK_TTL_SECONDS: u64 = 6 * 60 * 60;
const TRANSIENT_TTL_SECONDS: u64 = 10 * 60;
const REJECT_TTL_SECONDS: u64 = 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProbeVerdict {
    pub ok: bool,
    pub chat_only: bool,
    pub category: String,
    pub message: Option<String>,
    pub duration_ms: Option<u64>,
    pub fingerprint: String,
    pub at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CacheDocument {
    version: u32,
    entries: HashMap<String, ProbeVerdict>,
}

#[derive(Debug, Default)]
pub struct ProbeCache {
    entries: HashMap<String, ProbeVerdict>,
}

impl ProbeCache {
    pub fn load(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(document) = serde_json::from_str::<CacheDocument>(&text) else {
            return Self::default();
        };
        if document.version != VERSION {
            return Self::default();
        }
        Self {
            entries: document.entries,
        }
    }

    pub fn fresh(&self, model: &Model, now: u64) -> Option<ProbeVerdict> {
        let verdict = self.entries.get(&model.id)?;
        if verdict.fingerprint != fingerprint(model) {
            return None;
        }
        if now.saturating_sub(verdict.at) >= ttl_seconds(verdict) {
            return None;
        }
        Some(verdict.clone())
    }

    pub fn record(
        &mut self,
        model: &Model,
        mut verdict: ProbeVerdict,
        path: &Path,
    ) -> Result<(), AppError> {
        verdict.fingerprint = fingerprint(model);
        if verdict.at == 0 {
            verdict.at = unix_seconds();
        }
        self.entries.insert(model.id.clone(), verdict);
        self.flush(path)
    }

    pub fn prune(&mut self, models: &[Model], path: &Path) -> Result<(), AppError> {
        let alive: std::collections::HashSet<&str> =
            models.iter().map(|model| model.id.as_str()).collect();
        self.entries.retain(|id, _| alive.contains(id.as_str()));
        self.flush(path)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn flush(&self, path: &Path) -> Result<(), AppError> {
        let document = CacheDocument {
            version: VERSION,
            entries: self.entries.clone(),
        };
        atomic_write(path, &(serde_json::to_string_pretty(&document)? + "\n"))
    }
}

pub fn format_duration(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(value) if value < 1000 => format!("{value} ms"),
        Some(value) => format!("{:.1} 秒", value as f64 / 1000.0),
        None => "响应耗时 —".into(),
    }
}

pub fn fingerprint(model: &Model) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        model.toolcall,
        model.reasoning,
        model.images,
        model.context.unwrap_or(0),
        model.input.unwrap_or(0),
        model.output.unwrap_or(0)
    )
}
fn ttl_seconds(verdict: &ProbeVerdict) -> u64 {
    if verdict.ok {
        OK_TTL_SECONDS
    } else if matches!(verdict.category.as_str(), "timeout" | "rate_limit") {
        TRANSIENT_TTL_SECONDS
    } else {
        REJECT_TTL_SECONDS
    }
}
fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Model, ModelStatus};
    fn model() -> Model {
        Model {
            id: "opencode/test".into(),
            name: "Test".into(),
            context: Some(128),
            input: Some(128),
            output: Some(32),
            images: false,
            toolcall: true,
            reasoning: false,
            chat_only: false,
            status: ModelStatus::Available,
            timing: None,
            variants: HashMap::new(),
            category: None,
        }
    }
    #[test]
    fn success_uses_six_hour_ttl() {
        let dir = std::env::temp_dir().join(format!("solstice-cache-{}", std::process::id()));
        let path = dir.join("probe-cache.json");
        let mut cache = ProbeCache::default();
        let m = model();
        cache
            .record(
                &m,
                ProbeVerdict {
                    ok: true,
                    chat_only: false,
                    category: "available".into(),
                    message: None,
                    duration_ms: Some(20),
                    fingerprint: String::new(),
                    at: 100,
                },
                &path,
            )
            .unwrap();
        assert!(cache.fresh(&m, 100 + OK_TTL_SECONDS - 1).is_some());
        assert!(cache.fresh(&m, 100 + OK_TTL_SECONDS).is_none());
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn capability_change_invalidates() {
        let dir =
            std::env::temp_dir().join(format!("solstice-cache-change-{}", std::process::id()));
        let path = dir.join("probe-cache.json");
        let mut cache = ProbeCache::default();
        let m = model();
        cache
            .record(
                &m,
                ProbeVerdict {
                    ok: true,
                    chat_only: false,
                    category: "available".into(),
                    message: None,
                    duration_ms: None,
                    fingerprint: String::new(),
                    at: 100,
                },
                &path,
            )
            .unwrap();
        let mut changed = m.clone();
        changed.images = true;
        assert!(cache.fresh(&changed, 101).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn prune_removes_models_missing_from_catalog() {
        let dir = std::env::temp_dir().join(format!("solstice-cache-prune-{}", std::process::id()));
        let path = dir.join("probe-cache.json");
        let mut cache = ProbeCache::default();
        let m = model();
        cache
            .record(
                &m,
                ProbeVerdict {
                    ok: true,
                    chat_only: false,
                    category: "available".into(),
                    message: None,
                    duration_ms: Some(1),
                    fingerprint: String::new(),
                    at: 100,
                },
                &path,
            )
            .unwrap();
        cache.prune(&[], &path).unwrap();
        assert_eq!(cache.len(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_models_have_explicit_initial_timing() {
        let model = model();
        assert!(model.timing.is_none());
        // Catalog construction assigns the UI placeholder; this test documents
        // that cache verdicts are the only source of measured timing.
        assert!(format_duration(None).contains("响应耗时"));
    }

    #[test]
    fn transient_and_rejected_verdicts_use_shorter_ttls() {
        let dir = std::env::temp_dir().join(format!("solstice-cache-ttl-{}", std::process::id()));
        let path = dir.join("probe-cache.json");
        let m = model();
        for (category, ttl) in [
            ("timeout", TRANSIENT_TTL_SECONDS),
            ("rate_limit", TRANSIENT_TTL_SECONDS),
            ("quota", REJECT_TTL_SECONDS),
            ("access", REJECT_TTL_SECONDS),
        ] {
            let mut cache = ProbeCache::default();
            cache
                .record(
                    &m,
                    ProbeVerdict {
                        ok: false,
                        chat_only: false,
                        category: category.into(),
                        message: Some(category.into()),
                        duration_ms: None,
                        fingerprint: String::new(),
                        at: 100,
                    },
                    &path,
                )
                .unwrap();
            assert!(cache.fresh(&m, 100 + ttl - 1).is_some(), "{category}");
            assert!(cache.fresh(&m, 100 + ttl).is_none(), "{category}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_discards_corrupt_or_unknown_version_documents() {
        let dir = std::env::temp_dir().join(format!("solstice-cache-load-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("probe-cache.json");
        fs::write(&path, "not json").unwrap();
        assert_eq!(ProbeCache::load(&path).len(), 0);
        fs::write(&path, r#"{"version":999,"entries":{}}"#).unwrap();
        assert_eq!(ProbeCache::load(&path).len(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn record_persists_and_load_preserves_verdict() {
        let dir =
            std::env::temp_dir().join(format!("solstice-cache-roundtrip-{}", std::process::id()));
        let path = dir.join("probe-cache.json");
        let m = model();
        let verdict = ProbeVerdict {
            ok: false,
            chat_only: false,
            category: "quota".into(),
            message: Some("limit reached".into()),
            duration_ms: Some(73),
            fingerprint: String::new(),
            at: 123,
        };
        let mut cache = ProbeCache::default();
        cache.record(&m, verdict.clone(), &path).unwrap();
        let loaded = ProbeCache::load(&path).fresh(&m, 124).unwrap();
        assert_eq!(loaded.ok, verdict.ok);
        assert_eq!(loaded.category, verdict.category);
        assert_eq!(loaded.duration_ms, verdict.duration_ms);
        assert_eq!(loaded.at, verdict.at);
        assert_eq!(loaded.fingerprint, fingerprint(&m));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn format_duration_handles_milliseconds_seconds_and_missing() {
        assert_eq!(format_duration(Some(999)), "999 ms");
        assert_eq!(format_duration(Some(1_000)), "1.0 秒");
        assert_eq!(format_duration(Some(12_345)), "12.3 秒");
        assert_eq!(format_duration(None), "响应耗时 —");
    }
}
