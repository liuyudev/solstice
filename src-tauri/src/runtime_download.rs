use crate::error::AppError;
use base64::Engine;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha512};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tokio::io::AsyncWriteExt;

const REGISTRIES: [&str; 2] = [
    "https://registry.npmjs.org",
    "https://registry.npmmirror.com",
];

#[derive(Debug, Clone)]
pub struct RuntimeArtifact {
    pub package: String,
    pub version: String,
    pub url: String,
    pub mirrors: Vec<String>,
    pub integrity: String,
    pub binary_name: String,
}

#[derive(Debug, Deserialize)]
struct OverrideMetadata {
    version: String,
    url: String,
    #[serde(default)]
    mirrors: Vec<String>,
    #[serde(alias = "sha512")]
    integrity: String,
    #[serde(default = "default_binary_name")]
    binary_name: String,
    #[serde(default)]
    package: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistryVersion {
    name: String,
    version: String,
    dist: RegistryDist,
}
#[derive(Debug, Deserialize)]
struct RegistryDist {
    tarball: String,
    integrity: String,
}
#[derive(Debug, Deserialize)]
struct RegistryDocument {
    versions: std::collections::HashMap<String, RegistryVersion>,
}

fn default_binary_name() -> String {
    if cfg!(windows) {
        "opencode.exe".into()
    } else {
        "opencode".into()
    }
}

fn runtime_package() -> Result<String, AppError> {
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "darwin",
        "linux" => "linux",
        other => {
            return Err(AppError::Message(format!(
                "不支持的 OpenCode v1 runtime 平台：{other}"
            )));
        }
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => {
            return Err(AppError::Message(format!(
                "不支持的 OpenCode v1 runtime 架构：{other}"
            )));
        }
    };
    Ok(format!("opencode-{os}-{arch}"))
}

pub fn artifact_from_env() -> Result<Option<RuntimeArtifact>, AppError> {
    let Some(raw) = std::env::var("SOLSTICE_OPENCODE_RUNTIME_METADATA").ok() else {
        return Ok(None);
    };
    parse_override(&raw).map(Some)
}

pub async fn artifact_from_env_or_url() -> Result<Option<RuntimeArtifact>, AppError> {
    if let Some(value) = artifact_from_env()? {
        return Ok(Some(value));
    }
    if let Ok(url) = std::env::var("SOLSTICE_OPENCODE_RUNTIME_METADATA_URL") {
        if !url.trim().is_empty() {
            let response =
                Client::new().get(&url).send().await.map_err(|e| {
                    AppError::Message(format!("runtime metadata request failed: {e}"))
                })?;
            if !response.status().is_success() {
                return Err(AppError::Message(format!(
                    "runtime metadata returned HTTP {}",
                    response.status()
                )));
            }
            let text = response
                .text()
                .await
                .map_err(|e| AppError::Message(format!("runtime metadata body failed: {e}")))?;
            return parse_override(&text).map(Some);
        }
    }
    let package = runtime_package()?;
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Message(e.to_string()))?;
    let mut failures = Vec::new();
    for registry in REGISTRIES {
        let response = match client.get(format!("{registry}/{package}")).send().await {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                failures.push(format!("{registry}: HTTP {}", response.status()));
                continue;
            }
            Err(error) => {
                failures.push(format!("{registry}: {error}"));
                continue;
            }
        };
        let document: RegistryDocument = match response.json().await {
            Ok(document) => document,
            Err(error) => {
                failures.push(format!("{registry}: invalid registry JSON ({error})"));
                continue;
            }
        };
        if let Some(selected) = select_latest_v1(&package, document) {
            return Ok(Some(selected));
        }
        failures.push(format!("{registry}: no valid v1 package metadata"));
    }
    Err(AppError::Message(format!(
        "无法获取 OpenCode v1 runtime 元数据：{}",
        failures.join("；")
    )))
}

fn parse_override(raw: &str) -> Result<RuntimeArtifact, AppError> {
    let metadata: OverrideMetadata = serde_json::from_str(raw)
        .map_err(|e| AppError::Message(format!("invalid runtime metadata: {e}")))?;
    let package = metadata.package.unwrap_or(runtime_package()?);
    validate_artifact(RuntimeArtifact {
        package,
        version: metadata.version,
        url: metadata.url,
        mirrors: metadata.mirrors,
        integrity: metadata.integrity,
        binary_name: metadata.binary_name,
    })
}

fn select_latest_v1(package: &str, document: RegistryDocument) -> Option<RuntimeArtifact> {
    let mut versions = document
        .versions
        .into_values()
        .filter(|entry| entry.name == package && is_stable_v1(&entry.version))
        .collect::<Vec<_>>();
    versions.sort_by(|left, right| compare_semver(&left.version, &right.version));
    let chosen = versions.pop()?;
    let mirrors = REGISTRIES
        .iter()
        .filter(|registry| !chosen.dist.tarball.starts_with(**registry))
        .map(|registry| format!("{registry}/{package}/-/{package}-{}.tgz", chosen.version))
        .collect();
    validate_artifact(RuntimeArtifact {
        package: package.into(),
        version: chosen.version,
        url: chosen.dist.tarball,
        mirrors,
        integrity: chosen.dist.integrity,
        binary_name: default_binary_name(),
    })
    .ok()
}

fn validate_artifact(artifact: RuntimeArtifact) -> Result<RuntimeArtifact, AppError> {
    if !is_stable_v1(&artifact.version) {
        return Err(AppError::Message(format!(
            "只支持 OpenCode v1 runtime，metadata 版本为 {}",
            artifact.version
        )));
    }
    if artifact.package != runtime_package()? {
        return Err(AppError::Message(format!(
            "runtime package mismatch: {}",
            artifact.package
        )));
    }
    if !valid_tarball(&artifact.package, &artifact.version, &artifact.url)
        || !artifact.integrity.starts_with("sha512-")
    {
        return Err(AppError::Message(
            "runtime metadata tarball/integrity is not trusted".into(),
        ));
    }
    Ok(artifact)
}

fn valid_tarball(package: &str, version: &str, raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    REGISTRIES.iter().any(|registry| {
        let Ok(registry_url) = url::Url::parse(registry) else {
            return false;
        };
        url.origin() == registry_url.origin()
            && url
                .path()
                .starts_with(&format!("/{package}/-/{package}-{version}.tgz"))
    })
}

fn is_stable_v1(version: &str) -> bool {
    if version.contains(['-', '+']) {
        return false;
    }
    let core = version;
    let parts = core.split('.').collect::<Vec<_>>();
    parts.len() == 3 && parts[0] == "1" && parts.iter().all(|part| part.parse::<u64>().is_ok())
}

fn compare_semver(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |version: &str| {
        version
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parse(left).cmp(&parse(right))
}

pub async fn download_verified(
    data_dir: &Path,
    artifact: &RuntimeArtifact,
) -> Result<PathBuf, AppError> {
    validate_artifact(artifact.clone())?;
    let target_dir = data_dir.join("runtime").join(&artifact.version);
    let target = target_dir.join(&artifact.binary_name);
    if target.is_file() && verify_file(&target, &artifact.integrity)? {
        return Ok(target);
    }
    fs::create_dir_all(&target_dir)?;
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| AppError::Message(e.to_string()))?;
    let archive_path = target_dir.join(format!("runtime-{}.tgz.download", std::process::id()));
    let mut downloaded = false;
    for url in std::iter::once(artifact.url.clone()).chain(artifact.mirrors.iter().cloned()) {
        if !valid_tarball(&artifact.package, &artifact.version, &url) {
            continue;
        }
        let response = match client.get(&url).send().await {
            Ok(response) if response.status().is_success() => response,
            _ => continue,
        };
        let mut stream = response.bytes_stream();
        let mut file = tokio::fs::File::create(&archive_path).await?;
        let mut hasher = Sha512::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                AppError::Message(format!("OpenCode v1 runtime download stream failed: {e}"))
            })?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        let digest = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let expected = artifact
            .integrity
            .strip_prefix("sha512-")
            .unwrap_or(&artifact.integrity)
            .trim();
        if digest == expected {
            downloaded = true;
            break;
        }
        let _ = fs::remove_file(&archive_path);
    }
    if !downloaded {
        let _ = fs::remove_file(&archive_path);
        return Err(AppError::Message(
            "OpenCode v1 runtime download failed or SHA-512 integrity check failed".into(),
        ));
    }
    let expected_member = format!("package/bin/{}", artifact.binary_name);
    let archive = fs::File::open(&archive_path)?;
    let decoder = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(decoder);
    let mut found = false;
    let temp = target.with_extension(format!("download-{}", std::process::id()));
    for entry in tar
        .entries()
        .map_err(|e| AppError::Message(format!("invalid runtime tarball: {e}")))?
    {
        let mut entry =
            entry.map_err(|e| AppError::Message(format!("invalid runtime tar entry: {e}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| AppError::Message(e.to_string()))?
            .to_string_lossy()
            .replace('\\', "/");
        if path == expected_member {
            let mut out = fs::File::create(&temp)?;
            std::io::copy(&mut entry, &mut out)?;
            found = true;
            break;
        }
    }
    let _ = fs::remove_file(&archive_path);
    if !found {
        return Err(AppError::Message(format!(
            "runtime tarball missing {expected_member}"
        )));
    }
    if target.exists() {
        fs::remove_file(&target)?;
    }
    fs::rename(&temp, &target)?;
    set_executable(&target)?;
    Ok(target)
}

fn verify_file(path: &Path, expected: &str) -> Result<bool, AppError> {
    verify_bytes(&fs::read(path)?, expected).pipe(Ok)
}
fn verify_bytes(bytes: &[u8], expected: &str) -> bool {
    base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
        == expected.strip_prefix("sha512-").unwrap_or(expected).trim()
}
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}
#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path)?.permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p)?;
    Ok(())
}
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), AppError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_stable_v1_is_accepted() {
        assert!(is_stable_v1("1.19.6"));
        assert!(!is_stable_v1("2.0.0"));
        assert!(!is_stable_v1("1.2.0-beta.1"));
    }
    #[test]
    fn rejects_v2_or_untrusted_metadata() {
        let v2 = RuntimeArtifact {
            package: runtime_package().unwrap(),
            version: "2.4.3".into(),
            url: "https://registry.npmjs.org/x/-/x-2.4.3.tgz".into(),
            mirrors: vec![],
            integrity: "sha512-abc".into(),
            binary_name: default_binary_name(),
        };
        assert!(validate_artifact(v2).is_err());
    }
    #[test]
    fn verifies_sha512_integrity() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(b"hello"));
        assert!(verify_bytes(b"hello", &format!("sha512-{encoded}")));
    }
}
