//! `.dcplugin` ZIP archive extractor (pure Rust, zip-slip / symlink / bomb
//! safe) and persistent plugin installation registry.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};

use crate::error::PluginError;
use crate::manifest::{is_clean_relative_path, PluginManifest};

pub const MAX_ARCHIVE_FILES: usize = 256;
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CD_SIG: u32 = 0x0201_4b50;
const ZIP_LFH_SIG: u32 = 0x0403_4b50;

fn read_u16(b: &[u8], off: usize) -> Result<u16, PluginError> {
    let slice = b
        .get(off..off + 2)
        .ok_or_else(|| PluginError::Archive("truncated zip u16".into()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Result<u32, PluginError> {
    let slice = b
        .get(off..off + 4)
        .ok_or_else(|| PluginError::Archive("truncated zip u32".into()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Extracts a `.dcplugin` ZIP archive safely into `dest_dir`.
/// Supports Stored (0) and Deflate (8) entries, verifies CRC32, rejects
/// encrypted entries, symlinks, zip-slip paths, duplicate paths, > 256 files,
/// and > 32 MB total uncompressed bytes.
pub fn extract_dcplugin_zip(bytes: &[u8], dest_dir: &Path) -> Result<(), PluginError> {
    if bytes.len() < 22 {
        return Err(PluginError::Archive("archive too small".into()));
    }
    let search_start = bytes.len().saturating_sub(22 + 65535);
    let mut eocd_off = None;
    for i in (search_start..=bytes.len() - 22).rev() {
        if read_u32(bytes, i).ok() == Some(ZIP_EOCD_SIG) {
            eocd_off = Some(i);
            break;
        }
    }
    let eocd = eocd_off.ok_or_else(|| PluginError::Archive("zip EOCD record not found".into()))?;
    let total_entries = read_u16(bytes, eocd + 10)? as usize;
    let cd_size = read_u32(bytes, eocd + 12)? as usize;
    let cd_offset = read_u32(bytes, eocd + 16)? as usize;

    if total_entries > MAX_ARCHIVE_FILES {
        return Err(PluginError::Archive(format!(
            "archive has {total_entries} entries (max {MAX_ARCHIVE_FILES})"
        )));
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| PluginError::Archive("zip central directory overflow".into()))?;
    if cd_end > bytes.len() {
        return Err(PluginError::Archive("zip central directory out of bounds".into()));
    }

    fs::create_dir_all(dest_dir)?;

    let mut pos = cd_offset;
    let mut total_uncompressed: u64 = 0;
    let mut seen_paths = HashSet::new();

    for _ in 0..total_entries {
        if read_u32(bytes, pos)? != ZIP_CD_SIG {
            return Err(PluginError::Archive("invalid central directory signature".into()));
        }
        let flags = read_u16(bytes, pos + 8)?;
        if flags & 1 != 0 {
            return Err(PluginError::Archive("encrypted zip entries are not supported".into()));
        }
        let method = read_u16(bytes, pos + 10)?;
        let expected_crc = read_u32(bytes, pos + 16)?;
        let comp_size = read_u32(bytes, pos + 20)? as usize;
        let name_len = read_u16(bytes, pos + 28)? as usize;
        let extra_len = read_u16(bytes, pos + 30)? as usize;
        let comment_len = read_u16(bytes, pos + 32)? as usize;
        let external_attr = read_u32(bytes, pos + 38)?;
        let lfh_off = read_u32(bytes, pos + 42)? as usize;

        let name_bytes = bytes
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| PluginError::Archive("truncated zip entry name".into()))?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| PluginError::Archive("non-UTF-8 zip entry name".into()))?;

        pos = pos
            .checked_add(46 + name_len + extra_len + comment_len)
            .ok_or_else(|| PluginError::Archive("central directory offset overflow".into()))?;

        // Reject Unix symlinks.
        let unix_mode = external_attr >> 16;
        if (unix_mode & 0o170000) == 0o120000 {
            return Err(PluginError::Archive(format!("symlink entry rejected: '{name}'")));
        }

        // Skip explicit directory entries after checking they don't escape.
        if name.ends_with('/') {
            let trimmed = name.trim_end_matches('/');
            if !trimmed.is_empty() && !is_clean_relative_path(trimmed) {
                return Err(PluginError::Archive(format!("unsafe zip directory: '{name}'")));
            }
            continue;
        }

        if !is_clean_relative_path(name) {
            return Err(PluginError::Archive(format!("unsafe zip path: '{name}'")));
        }
        if !seen_paths.insert(name.to_string()) {
            return Err(PluginError::Archive(format!("duplicate zip entry: '{name}'")));
        }

        if read_u32(bytes, lfh_off)? != ZIP_LFH_SIG {
            return Err(PluginError::Archive("invalid local file header signature".into()));
        }
        let lfh_name_len = read_u16(bytes, lfh_off + 26)? as usize;
        let lfh_extra_len = read_u16(bytes, lfh_off + 28)? as usize;
        let data_start = lfh_off
            .checked_add(30 + lfh_name_len + lfh_extra_len)
            .ok_or_else(|| PluginError::Archive("local header overflow".into()))?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| PluginError::Archive("entry data overflow".into()))?;
        let comp_data = bytes
            .get(data_start..data_end)
            .ok_or_else(|| PluginError::Archive("truncated zip entry data".into()))?;

        let remaining = MAX_ARCHIVE_UNCOMPRESSED_BYTES.saturating_sub(total_uncompressed);
        let decoded = match method {
            0 => {
                if (comp_data.len() as u64) > remaining {
                    return Err(PluginError::Archive("archive exceeds 32 MB uncompressed limit".into()));
                }
                comp_data.to_vec()
            }
            8 => {
                let mut decoder = DeflateDecoder::new(comp_data).take(remaining.saturating_add(1));
                let mut out = Vec::new();
                decoder
                    .read_to_end(&mut out)
                    .map_err(|e| PluginError::Archive(format!("deflate error in '{name}': {e}")))?;
                if (out.len() as u64) > remaining {
                    return Err(PluginError::Archive("archive exceeds 32 MB uncompressed limit".into()));
                }
                out
            }
            other => {
                return Err(PluginError::Archive(format!(
                    "unsupported zip compression method {other}"
                )));
            }
        };

        let crc = crc32fast::hash(&decoded);
        if crc != expected_crc {
            return Err(PluginError::Archive(format!(
                "CRC mismatch for '{name}' (expected {expected_crc:#x}, got {crc:#x})"
            )));
        }

        total_uncompressed = total_uncompressed.saturating_add(decoded.len() as u64);
        let dest = dest_dir.join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &decoded)?;
    }

    Ok(())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedPluginState {
    enabled: bool,
    consented_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RegistryStateFile {
    plugins: BTreeMap<String, PersistedPluginState>,
}

#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub install_dir: PathBuf,
    pub wasm_path: PathBuf,
    pub enabled: bool,
    pub consented_fingerprint: Option<String>,
    pub needs_reconsent: bool,
}

impl InstalledPlugin {
    pub fn can_activate(&self) -> bool {
        self.enabled && !self.needs_reconsent
    }
}

/// Manages installed plugins under `<user_data_dir>/plugins/` and their
/// enable/consent state in `<user_data_dir>/plugins/state.json`.
pub struct PluginRegistry {
    plugins_dir: PathBuf,
    data_dir: PathBuf,
    state_path: PathBuf,
    state: RegistryStateFile,
    installed: BTreeMap<String, InstalledPlugin>,
}

impl PluginRegistry {
    pub fn new(user_data_dir: &Path) -> Self {
        let plugins_dir = user_data_dir.join("plugins");
        let data_dir = user_data_dir.join("plugin-data");
        let state_path = plugins_dir.join("state.json");
        Self {
            plugins_dir,
            data_dir,
            state_path,
            state: RegistryStateFile::default(),
            installed: BTreeMap::new(),
        }
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn scan(&mut self) -> Result<(), PluginError> {
        self.installed.clear();
        if let Ok(raw) = fs::read_to_string(&self.state_path) {
            if let Ok(parsed) = serde_json::from_str::<RegistryStateFile>(&raw) {
                self.state = parsed;
            }
        }
        if !self.plugins_dir.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(&self.plugins_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("plugin.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = PluginManifest::parse_and_validate(&raw) else {
                log::warn!("[plugins] skipping invalid manifest at {}", manifest_path.display());
                continue;
            };
            let wasm_path = path.join(&manifest.plugin.entry);
            if !wasm_path.is_file() {
                log::warn!("[plugins] missing entry wasm at {}", wasm_path.display());
                continue;
            }
            let id = manifest.plugin.id.clone();
            let fp = manifest.capability_fingerprint();
            let persisted = self.state.plugins.get(&id).cloned().unwrap_or_default();
            let needs_reconsent = persisted
                .consented_fingerprint
                .as_deref()
                .map(|c| c != fp)
                .unwrap_or(persisted.enabled);
            self.installed.insert(
                id,
                InstalledPlugin {
                    manifest,
                    install_dir: path,
                    wasm_path,
                    enabled: persisted.enabled,
                    consented_fingerprint: persisted.consented_fingerprint,
                    needs_reconsent,
                },
            );
        }
        Ok(())
    }

    pub fn list(&self) -> impl Iterator<Item = &InstalledPlugin> {
        self.installed.values()
    }

    pub fn get(&self, plugin_id: &str) -> Option<&InstalledPlugin> {
        self.installed.get(plugin_id)
    }

    fn save_state(&self) -> Result<(), PluginError> {
        fs::create_dir_all(&self.plugins_dir)?;
        let raw = serde_json::to_string_pretty(&self.state)
            .map_err(|e| PluginError::Io(e.to_string()))?;
        let tmp = self.plugins_dir.join(format!(".state.json.tmp.{}", std::process::id()));
        fs::write(&tmp, raw)?;
        if let Err(err) = fs::rename(&tmp, &self.state_path) {
            let _ = fs::remove_file(&tmp);
            return Err(PluginError::Io(err.to_string()));
        }
        Ok(())
    }

    fn finalize_staged(&mut self, staging: &Path) -> Result<InstalledPlugin, PluginError> {
        let manifest_path = staging.join("plugin.toml");
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|_| PluginError::Manifest("missing plugin.toml in package".into()))?;
        let manifest = PluginManifest::parse_and_validate(&raw)?;
        let wasm_path = staging.join(&manifest.plugin.entry);
        if !wasm_path.is_file() {
            return Err(PluginError::Manifest(format!(
                "missing entry file '{}'",
                manifest.plugin.entry
            )));
        }
        let id = manifest.plugin.id.clone();
        let dest = self.plugins_dir.join(&id);
        if dest.exists() {
            fs::remove_dir_all(&dest)?;
        }
        fs::rename(staging, &dest)?;

        let fp = manifest.capability_fingerprint();
        let prev = self.state.plugins.get(&id).cloned().unwrap_or_default();
        let needs_reconsent = prev
            .consented_fingerprint
            .as_deref()
            .map(|c| c != fp)
            .unwrap_or(true);
        let enabled = prev.enabled && !needs_reconsent;

        self.state.plugins.insert(
            id.clone(),
            PersistedPluginState {
                enabled,
                consented_fingerprint: prev.consented_fingerprint,
            },
        );
        self.save_state()?;

        let record = InstalledPlugin {
            wasm_path: dest.join(&manifest.plugin.entry),
            install_dir: dest,
            manifest,
            enabled,
            consented_fingerprint: self.state.plugins[&id].consented_fingerprint.clone(),
            needs_reconsent,
        };
        self.installed.insert(id, record.clone());
        Ok(record)
    }

    pub fn install_archive(&mut self, zip_path: &Path) -> Result<InstalledPlugin, PluginError> {
        let bytes = fs::read(zip_path)?;
        fs::create_dir_all(&self.plugins_dir)?;
        let staging = self.plugins_dir.join(format!(".staging-{}", std::process::id()));
        if staging.exists() {
            let _ = fs::remove_dir_all(&staging);
        }
        let res = extract_dcplugin_zip(&bytes, &staging).and_then(|()| self.finalize_staged(&staging));
        if res.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        res
    }

    pub fn install_directory(&mut self, src_dir: &Path) -> Result<InstalledPlugin, PluginError> {
        if !src_dir.is_dir() {
            return Err(PluginError::Archive("source path is not a directory".into()));
        }
        fs::create_dir_all(&self.plugins_dir)?;
        let staging = self.plugins_dir.join(format!(".staging-{}", std::process::id()));
        if staging.exists() {
            let _ = fs::remove_dir_all(&staging);
        }
        let res = copy_dir_safe(src_dir, &staging).and_then(|()| self.finalize_staged(&staging));
        if res.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        res
    }

    /// Enable or disable a plugin. Enabling requires passing the exact current
    /// `capability_fingerprint()` consented to by the user.
    pub fn set_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
        consent_fingerprint: Option<&str>,
    ) -> Result<(), PluginError> {
        let entry = self
            .installed
            .get_mut(plugin_id)
            .ok_or_else(|| PluginError::Manifest(format!("plugin '{plugin_id}' not installed")))?;
        let current_fp = entry.manifest.capability_fingerprint();
        if enabled {
            let agreed = consent_fingerprint == Some(current_fp.as_str())
                || entry.consented_fingerprint.as_deref() == Some(current_fp.as_str());
            if !agreed {
                return Err(PluginError::CapabilityDenied(
                    "user consent required for current plugin capabilities".into(),
                ));
            }
            entry.consented_fingerprint = Some(current_fp.clone());
            entry.needs_reconsent = false;
        }
        entry.enabled = enabled;
        self.state.plugins.insert(
            plugin_id.to_string(),
            PersistedPluginState {
                enabled: entry.enabled,
                consented_fingerprint: entry.consented_fingerprint.clone(),
            },
        );
        self.save_state()
    }

    pub fn uninstall(&mut self, plugin_id: &str, delete_data: bool) -> Result<(), PluginError> {
        if let Some(entry) = self.installed.remove(plugin_id) {
            if entry.install_dir.exists() {
                fs::remove_dir_all(&entry.install_dir)?;
            }
        }
        self.state.plugins.remove(plugin_id);
        self.save_state()?;
        if delete_data {
            let data = self.data_dir.join(plugin_id);
            if data.exists() {
                fs::remove_dir_all(&data)?;
            }
        }
        Ok(())
    }
}

fn copy_dir_safe(src: &Path, dst: &Path) -> Result<(), PluginError> {
    let mut total_bytes: u64 = 0;
    let mut count: usize = 0;
    copy_dir_inner(src, dst, &mut total_bytes, &mut count)
}

fn copy_dir_inner(
    src: &Path,
    dst: &Path,
    total_bytes: &mut u64,
    count: &mut usize,
) -> Result<(), PluginError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(PluginError::Archive("symlinks are not permitted in plugin packages".into()));
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_inner(&path, &target, total_bytes, count)?;
        } else if meta.is_file() {
            *count += 1;
            if *count > MAX_ARCHIVE_FILES {
                return Err(PluginError::Archive("package exceeds max file count".into()));
            }
            *total_bytes = total_bytes.saturating_add(meta.len());
            if *total_bytes > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
                return Err(PluginError::Archive("package exceeds 32 MB limit".into()));
            }
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    /// Minimal ZIP builder for unit tests (supports Stored & Deflate).
    fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, deflate) in entries {
            let lfh_off = out.len() as u32;
            let crc = crc32fast::hash(data);
            let (method, comp): (u16, Vec<u8>) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, data.to_vec())
            };
            // Local file header
            out.extend_from_slice(&ZIP_LFH_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&comp);

            // Central directory header
            cd.extend_from_slice(&ZIP_CD_SIG.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    const SAMPLE_MANIFEST: &str = r#"
[plugin]
id = "org.decibell.sample"
name = "Sample Plugin"
version = "0.1.0"
api_version = 1
entry = "plugin.wasm"
[capabilities]
stream_overlay = true
"#;

    const SAMPLE_MANIFEST_EXPANDED: &str = r#"
[plugin]
id = "org.decibell.sample"
name = "Sample Plugin"
version = "0.2.0"
api_version = 1
entry = "plugin.wasm"
[capabilities]
stream_overlay = true
stream_sideband = true
"#;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "decibell-plugins-inst-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn zip_install_consent_and_reconsent_on_upgrade() {
        let root = temp_dir("flow");
        let zip1 = root.join("v1.dcplugin");
        fs::write(
            &zip1,
            build_zip(&[
                ("plugin.toml", SAMPLE_MANIFEST.as_bytes(), false),
                ("plugin.wasm", b"\0asm\x01\0\0\0", true),
            ]),
        )
        .unwrap();

        let mut reg = PluginRegistry::new(&root);
        let p = reg.install_archive(&zip1).unwrap();
        assert!(!p.enabled);
        assert!(p.needs_reconsent);

        // Cannot enable without consenting to current fingerprint.
        assert!(matches!(
            reg.set_enabled(&p.manifest.plugin.id, true, None),
            Err(PluginError::CapabilityDenied(_))
        ));
        let fp = p.manifest.capability_fingerprint();
        reg.set_enabled(&p.manifest.plugin.id, true, Some(&fp)).unwrap();
        assert!(reg.get("org.decibell.sample").unwrap().can_activate());

        // Reload from disk preserves enabled state.
        let mut reg2 = PluginRegistry::new(&root);
        reg2.scan().unwrap();
        assert!(reg2.get("org.decibell.sample").unwrap().can_activate());

        // Upgrading with new capability pauses and marks needs_reconsent.
        let zip2 = root.join("v2.dcplugin");
        fs::write(
            &zip2,
            build_zip(&[
                ("plugin.toml", SAMPLE_MANIFEST_EXPANDED.as_bytes(), true),
                ("plugin.wasm", b"\0asm\x01\0\0\0", false),
            ]),
        )
        .unwrap();
        let p2 = reg2.install_archive(&zip2).unwrap();
        assert!(!p2.enabled);
        assert!(p2.needs_reconsent);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_rejects_slip_and_crc_mismatch() {
        let root = temp_dir("badzip");
        let slip = build_zip(&[("../evil.txt", b"nope", false)]);
        assert!(matches!(
            extract_dcplugin_zip(&slip, &root.join("out1")),
            Err(PluginError::Archive(_))
        ));

        let mut bad_crc = build_zip(&[("a.txt", b"hello", false)]);
        // Flip one byte in the stored payload data (right before CD).
        let pos = bad_crc.iter().position(|&b| b == b'h').unwrap();
        bad_crc[pos] = b'j';
        assert!(matches!(
            extract_dcplugin_zip(&bad_crc, &root.join("out2")),
            Err(PluginError::Archive(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }
}
