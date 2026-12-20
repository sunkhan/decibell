//! `plugin.toml` manifest parsing, validation, and capability fingerprinting.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::error::PluginError;

pub const SUPPORTED_API_VERSION: u32 = 1;
pub const MAX_PLUGIN_ID_LEN: usize = 64;
pub const DEFAULT_MEMORY_LIMIT_MB: u32 = 16;
pub const MAX_MEMORY_LIMIT_MB: u32 = 64;
pub const DEFAULT_FUEL_PER_CALL: u64 = 5_000_000;
pub const MIN_FUEL_PER_CALL: u64 = 10_000;
pub const MAX_FUEL_PER_CALL: u64 = 200_000_000;
pub const DEFAULT_INGEST_MAX_BODY_KB: u32 = 256;
pub const MAX_INGEST_MAX_BODY_KB: u32 = 512;
pub const DEFAULT_FETCH_MAX_RESPONSE_MB: u32 = 4;
pub const MAX_FETCH_MAX_RESPONSE_MB: u32 = 16;
pub const DEFAULT_STORAGE_MAX_MB: u32 = 32;
pub const MAX_STORAGE_MAX_MB: u32 = 128;
pub const MAX_STEAM_ALLOWED_PATHS: usize = 8;

/// Validates a reverse-DNS plugin identifier: 3..=64 ASCII bytes, starting
/// with `[a-z0-9]`, remaining bytes `[a-z0-9._-]`. Mirrors
/// `decibell_core::plugin_sideband::is_valid_plugin_id`.
pub fn is_valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 3 || bytes.len() > MAX_PLUGIN_ID_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..].iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-'
    })
}

/// Validates a clean relative path using forward slashes only (no `..`, no
/// root, no backslashes, no Windows drive prefixes, no NUL bytes).
pub fn is_clean_relative_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') || rel.contains(':') {
        return false;
    }
    if rel.starts_with('/') || rel.ends_with('/') {
        return false;
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return false;
    }
    let mut count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    return false;
                }
                count += 1;
            }
            _ => return false,
        }
    }
    count > 0
}

fn is_valid_public_allow_host(raw: &str) -> bool {
    let host = raw.trim().to_ascii_lowercase();
    if host.is_empty() || host != raw || host.ends_with('.') || host.starts_with('.') {
        return false;
    }
    if host.contains('*') || host.contains('/') || host.contains(':') || host.contains(' ') {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return false;
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".localdomain")
        || host.ends_with(".home.arpa")
    {
        return false;
    }
    // Must contain at least one dot and valid LDH labels.
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn default_memory_limit_mb() -> u32 {
    DEFAULT_MEMORY_LIMIT_MB
}

fn default_fuel_per_call() -> u64 {
    DEFAULT_FUEL_PER_CALL
}

fn default_ingest_max_body_kb() -> u32 {
    DEFAULT_INGEST_MAX_BODY_KB
}

fn default_fetch_max_response_mb() -> u32 {
    DEFAULT_FETCH_MAX_RESPONSE_MB
}

fn default_storage_max_mb() -> u32 {
    DEFAULT_STORAGE_MAX_MB
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub plugin: PluginMeta,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub activation: ActivationConfig,
    #[serde(default)]
    pub capabilities: CapabilitiesConfig,
    #[serde(default)]
    pub ui: UiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub entry: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default = "default_memory_limit_mb")]
    pub memory_limit_mb: u32,
    #[serde(default = "default_fuel_per_call")]
    pub fuel_per_call: u64,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            memory_limit_mb: DEFAULT_MEMORY_LIMIT_MB,
            fuel_per_call: DEFAULT_FUEL_PER_CALL,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivationConfig {
    #[serde(default)]
    pub on_stream_start: bool,
    #[serde(default)]
    pub on_stream_watch: bool,
    #[serde(default)]
    pub steam_app_ids: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesConfig {
    #[serde(default)]
    pub stream_sideband: bool,
    #[serde(default)]
    pub stream_overlay: bool,
    #[serde(default)]
    pub local_http_ingest: Option<LocalHttpIngestCap>,
    #[serde(default)]
    pub http_fetch: Option<HttpFetchCap>,
    #[serde(default)]
    pub steam_game_config: Option<SteamGameConfigCap>,
    #[serde(default)]
    pub plugin_storage: Option<PluginStorageCap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalHttpIngestCap {
    pub path: String,
    #[serde(default = "default_ingest_max_body_kb")]
    pub max_body_kb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpFetchCap {
    pub allow_hosts: Vec<String>,
    #[serde(default = "default_fetch_max_response_mb")]
    pub max_response_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamGameConfigCap {
    pub app_id: u32,
    pub allowed_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStorageCap {
    #[serde(default = "default_storage_max_mb")]
    pub max_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActionSpec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default)]
    pub overlay_toggle_label: Option<String>,
    #[serde(default)]
    pub inspector_title: Option<String>,
    #[serde(default)]
    pub actions: Vec<PluginActionSpec>,
}

impl PluginManifest {
    pub fn parse_and_validate(toml_str: &str) -> Result<Self, PluginError> {
        let manifest: PluginManifest = toml::from_str(toml_str)
            .map_err(|e| PluginError::Manifest(format!("failed to parse plugin.toml: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), PluginError> {
        if !is_valid_plugin_id(&self.plugin.id) {
            return Err(PluginError::InvalidId(self.plugin.id.clone()));
        }
        if self.plugin.name.trim().is_empty() || self.plugin.name.len() > 80 {
            return Err(PluginError::Manifest("plugin.name must be 1..=80 bytes".into()));
        }
        if self.plugin.version.trim().is_empty() || self.plugin.version.len() > 32 {
            return Err(PluginError::Manifest("plugin.version must be 1..=32 bytes".into()));
        }
        if self.plugin.api_version != SUPPORTED_API_VERSION {
            return Err(PluginError::Manifest(format!(
                "unsupported api_version {} (expected {SUPPORTED_API_VERSION})",
                self.plugin.api_version
            )));
        }
        if !is_clean_relative_path(&self.plugin.entry) || !self.plugin.entry.ends_with(".wasm") {
            return Err(PluginError::Manifest(
                "plugin.entry must be a clean relative .wasm path".into(),
            ));
        }
        if let Some(icon) = &self.plugin.icon {
            if !is_clean_relative_path(icon) {
                return Err(PluginError::Manifest("plugin.icon must be a clean relative path".into()));
            }
        }
        if self.runtime.memory_limit_mb == 0 || self.runtime.memory_limit_mb > MAX_MEMORY_LIMIT_MB {
            return Err(PluginError::Manifest(format!(
                "runtime.memory_limit_mb must be 1..={MAX_MEMORY_LIMIT_MB}"
            )));
        }
        if self.runtime.fuel_per_call < MIN_FUEL_PER_CALL
            || self.runtime.fuel_per_call > MAX_FUEL_PER_CALL
        {
            return Err(PluginError::Manifest(format!(
                "runtime.fuel_per_call must be {MIN_FUEL_PER_CALL}..={MAX_FUEL_PER_CALL}"
            )));
        }

        if let Some(ingest) = &self.capabilities.local_http_ingest {
            let exact = format!("/ingest/{}", self.plugin.id);
            let prefix = format!("{exact}/");
            if (ingest.path != exact && !ingest.path.starts_with(&prefix))
                || ingest.path.contains("..")
                || ingest.path.contains('?')
                || ingest.path.contains('#')
                || ingest.path.contains('\\')
            {
                return Err(PluginError::Manifest(format!(
                    "capabilities.local_http_ingest.path must be '{exact}' or start with '{prefix}'"
                )));
            }
            if ingest.max_body_kb == 0 || ingest.max_body_kb > MAX_INGEST_MAX_BODY_KB {
                return Err(PluginError::Manifest(format!(
                    "capabilities.local_http_ingest.max_body_kb must be 1..={MAX_INGEST_MAX_BODY_KB}"
                )));
            }
        }

        if let Some(fetch) = &self.capabilities.http_fetch {
            if fetch.allow_hosts.is_empty() {
                return Err(PluginError::Manifest(
                    "capabilities.http_fetch.allow_hosts must not be empty".into(),
                ));
            }
            for host in &fetch.allow_hosts {
                if !is_valid_public_allow_host(host) {
                    return Err(PluginError::Manifest(format!(
                        "invalid or non-public allow_hosts entry: '{host}'"
                    )));
                }
            }
            if fetch.max_response_mb == 0 || fetch.max_response_mb > MAX_FETCH_MAX_RESPONSE_MB {
                return Err(PluginError::Manifest(format!(
                    "capabilities.http_fetch.max_response_mb must be 1..={MAX_FETCH_MAX_RESPONSE_MB}"
                )));
            }
        }

        if let Some(steam) = &self.capabilities.steam_game_config {
            if steam.app_id == 0 {
                return Err(PluginError::Manifest(
                    "capabilities.steam_game_config.app_id must be > 0".into(),
                ));
            }
            if steam.allowed_paths.is_empty() || steam.allowed_paths.len() > MAX_STEAM_ALLOWED_PATHS
            {
                return Err(PluginError::Manifest(format!(
                    "capabilities.steam_game_config.allowed_paths must contain 1..={MAX_STEAM_ALLOWED_PATHS} entries"
                )));
            }
            for path in &steam.allowed_paths {
                if !is_clean_relative_path(path) {
                    return Err(PluginError::Manifest(format!(
                        "invalid steam_game_config allowed path: '{path}'"
                    )));
                }
            }
        }

        if let Some(storage) = &self.capabilities.plugin_storage {
            if storage.max_mb == 0 || storage.max_mb > MAX_STORAGE_MAX_MB {
                return Err(PluginError::Manifest(format!(
                    "capabilities.plugin_storage.max_mb must be 1..={MAX_STORAGE_MAX_MB}"
                )));
            }
        }

        Ok(())
    }

    /// Canonical serialized fingerprint of all granted capabilities.
    /// Any permission addition or expansion changes this string, prompting
    /// re-consent before the updated plugin may activate.
    pub fn capability_fingerprint(&self) -> String {
        let mut parts = Vec::new();
        parts.push(format!("sideband={}", self.capabilities.stream_sideband));
        parts.push(format!("overlay={}", self.capabilities.stream_overlay));
        if let Some(ingest) = &self.capabilities.local_http_ingest {
            parts.push(format!("ingest={}:{}kb", ingest.path, ingest.max_body_kb));
        }
        if let Some(fetch) = &self.capabilities.http_fetch {
            let hosts: BTreeSet<&str> = fetch.allow_hosts.iter().map(String::as_str).collect();
            let joined = hosts.into_iter().collect::<Vec<_>>().join(",");
            parts.push(format!("fetch={joined}:{}mb", fetch.max_response_mb));
        }
        if let Some(steam) = &self.capabilities.steam_game_config {
            let paths: BTreeSet<&str> = steam.allowed_paths.iter().map(String::as_str).collect();
            let joined = paths.into_iter().collect::<Vec<_>>().join(",");
            parts.push(format!("steam={}:{joined}", steam.app_id));
        }
        if let Some(storage) = &self.capabilities.plugin_storage {
            parts.push(format!("storage={}mb", storage.max_mb));
        }
        format!("v1|{}", parts.join("|"))
    }

    /// Human-readable permission summaries for the install/enable consent UI.
    pub fn permission_summaries(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.capabilities.stream_sideband {
            out.push("Send & receive end-to-end encrypted stream data".into());
        }
        if self.capabilities.stream_overlay {
            out.push("Draw interactive tooltips and overlays on watched streams".into());
        }
        if let Some(ingest) = &self.capabilities.local_http_ingest {
            out.push(format!(
                "Accept local game data on loopback {} (max {} KB)",
                ingest.path, ingest.max_body_kb
            ));
        }
        if let Some(fetch) = &self.capabilities.http_fetch {
            out.push(format!(
                "Fetch HTTPS data from: {} (max {} MB)",
                fetch.allow_hosts.join(", "),
                fetch.max_response_mb
            ));
        }
        if let Some(steam) = &self.capabilities.steam_game_config {
            out.push(format!(
                "Request consent to write/remove config in Steam app {}: {}",
                steam.app_id,
                steam.allowed_paths.join(", ")
            ));
        }
        if let Some(storage) = &self.capabilities.plugin_storage {
            out.push(format!(
                "Store cached data locally (up to {} MB)",
                storage.max_mb
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_DOTA: &str = r#"
[plugin]
id = "org.decibell.dota2-tooltips"
name = "Dota 2 Tooltips"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
description = "Hover tooltips for Dota 2 streams."
author = "Decibell Contributors"
license = "MIT"

[runtime]
memory_limit_mb = 16
fuel_per_call = 5000000

[activation]
on_stream_start = true
on_stream_watch = true
steam_app_ids = [570]

[capabilities]
stream_sideband = true
stream_overlay = true
local_http_ingest = { path = "/ingest/org.decibell.dota2-tooltips", max_body_kb = 256 }
http_fetch = { allow_hosts = ["www.dota2.com"], max_response_mb = 8 }
steam_game_config = { app_id = 570, allowed_paths = ["game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg"] }
plugin_storage = { max_mb = 32 }

[ui]
overlay_toggle_label = "Dota 2 Tooltips"
inspector_title = "Hero Inspector"
"#;

    #[test]
    fn parses_valid_manifest_and_summaries() {
        let m = PluginManifest::parse_and_validate(VALID_DOTA).expect("valid");
        assert_eq!(m.plugin.id, "org.decibell.dota2-tooltips");
        assert_eq!(m.runtime.memory_limit_mb, 16);
        assert!(m.capabilities.stream_sideband);
        assert_eq!(m.permission_summaries().len(), 6);
    }

    #[test]
    fn rejects_invalid_ids_versions_limits_and_paths() {
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("api_version = 1", "api_version = 2")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("memory_limit_mb = 16", "memory_limit_mb = 128")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("org.decibell.dota2-tooltips", "Bad.ID")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("plugin.wasm", "../escape.wasm")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("www.dota2.com", "*.dota2.com")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("www.dota2.com", "127.0.0.1")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("www.dota2.com", "localhost")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("/ingest/org.decibell.dota2-tooltips", "/ingest/other")).is_err());
        assert!(PluginManifest::parse_and_validate(&VALID_DOTA.replace("game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg", "game/../escape.cfg")).is_err());
    }

    #[test]
    fn fingerprint_changes_when_capabilities_expand() {
        let base = PluginManifest::parse_and_validate(VALID_DOTA).unwrap();
        let expanded = PluginManifest::parse_and_validate(
            &VALID_DOTA.replace("[\"www.dota2.com\"]", "[\"www.dota2.com\", \"example.com\"]"),
        )
        .unwrap();
        assert_ne!(base.capability_fingerprint(), expanded.capability_fingerprint());

        // Host ordering does not cause spurious re-consent.
        let reordered = PluginManifest::parse_and_validate(
            &VALID_DOTA.replace("[\"www.dota2.com\"]", "[\"example.com\", \"www.dota2.com\"]"),
        )
        .unwrap();
        assert_eq!(expanded.capability_fingerprint(), reordered.capability_fingerprint());
    }
}
