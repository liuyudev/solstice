use serde::Serialize;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub candidates: Vec<String>,
    pub errors: Vec<String>,
}

pub fn find_workbuddy_configs() -> SearchResult {
    let mut candidates = Vec::new();
    let mut errors = Vec::new();
    let mut stack = roots();
    let mut visited = std::collections::HashSet::new();
    while let Some(directory) = stack.pop() {
        let key = directory.to_string_lossy().to_lowercase();
        if !visited.insert(key) {
            continue;
        }
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(value) => value,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.eq_ignore_ascii_case(".workbuddy") {
                    let candidate = path.join("models.json");
                    match validate_candidate(&candidate) {
                        Ok(true) => candidates.push(candidate),
                        Ok(false) => {}
                        Err(error) => errors.push(error),
                    }
                }
                if !matches!(
                    name.as_str(),
                    "node_modules"
                        | ".git"
                        | "Windows"
                        | "$Recycle.Bin"
                        | "System Volume Information"
                ) {
                    stack.push(path);
                }
            }
        }
    }
    candidates.sort_by(|a, b| {
        let at = fs::metadata(a).and_then(|m| m.accessed()).ok();
        let bt = fs::metadata(b).and_then(|m| m.accessed()).ok();
        bt.cmp(&at).then_with(|| a.cmp(b))
    });
    candidates.dedup();
    SearchResult {
        candidates: candidates
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        errors,
    }
}
fn validate_candidate(path: &Path) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    };
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: invalid JSON ({e})", path.display()))?;
    let entries = document
        .as_array()
        .or_else(|| document.get("models").and_then(Value::as_array));
    let Some(entries) = entries else {
        return Ok(false);
    };
    Ok(entries.iter().any(|e| {
        e.get("solsticeOwner").is_some()
            || e.get("ocFerryOwner").is_some()
            || e.get("buddyBridgeOwner").is_some()
            || (e.get("vendor").and_then(Value::as_str) == Some("Custom")
                && e.get("id").is_some()
                && e.get("url").is_some())
    }))
}
fn roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA"] {
        if let Some(value) = std::env::var_os(key) {
            roots.push(PathBuf::from(value));
        }
    }
    if cfg!(windows) {
        for letter in b'C'..=b'Z' {
            roots.push(PathBuf::from(format!("{}:\\", letter as char)));
        }
    }
    roots
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unowned_models_file() {
        let temp = std::env::temp_dir().join(format!("solstice-finder-{}", std::process::id()));
        fs::create_dir_all(temp.join(".workbuddy")).unwrap();
        fs::write(temp.join(".workbuddy/models.json"), "[]").unwrap();
        assert!(!validate_candidate(&temp.join(".workbuddy/models.json")).unwrap());
        let _ = fs::remove_dir_all(temp);
    }
}
