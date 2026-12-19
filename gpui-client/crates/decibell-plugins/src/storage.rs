//! Quota-enforced, traversal-safe per-plugin key-value blob storage.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::PluginError;
use crate::manifest::is_valid_plugin_id;

pub const MAX_STORAGE_KEY_LEN: usize = 128;

pub fn is_valid_storage_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_STORAGE_KEY_LEN {
        return false;
    }
    if key == "." || key == ".." {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Scoped storage rooted at `<data_root>/<plugin_id>/`.
#[derive(Debug, Clone)]
pub struct PluginStorage {
    root: PathBuf,
    max_bytes: u64,
}

impl PluginStorage {
    pub fn new(data_root: PathBuf, plugin_id: &str, max_bytes: u64) -> Result<Self, PluginError> {
        if !is_valid_plugin_id(plugin_id) {
            return Err(PluginError::InvalidId(plugin_id.to_string()));
        }
        Ok(Self {
            root: data_root.join(plugin_id),
            max_bytes,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    fn key_path(&self, key: &str) -> Result<PathBuf, PluginError> {
        if !is_valid_storage_key(key) {
            return Err(PluginError::PathEscape(format!("invalid storage key: '{key}'")));
        }
        Ok(self.root.join(key))
    }

    pub fn total_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    }

    pub fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PluginError> {
        let path = self.key_path(key)?;
        if !path.exists() {
            return Ok(None);
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(PluginError::PathEscape(format!(
                "refusing to read non-regular file for key '{key}'"
            )));
        }
        Ok(Some(fs::read(&path)?))
    }

    pub fn write(&self, key: &str, value: &[u8]) -> Result<(), PluginError> {
        let path = self.key_path(key)?;
        let new_len = value.len() as u64;
        let existing_len = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        let current = self.total_bytes();
        let projected = current.saturating_sub(existing_len).saturating_add(new_len);
        if projected > self.max_bytes {
            return Err(PluginError::StorageQuota(format!(
                "write of {new_len} bytes would use {projected} / {} bytes",
                self.max_bytes
            )));
        }
        fs::create_dir_all(&self.root)?;
        let tmp = self.root.join(format!(".{key}.tmp.{}", std::process::id()));
        fs::write(&tmp, value)?;
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(PluginError::Io(err.to_string()));
        }
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<bool, PluginError> {
        let path = self.key_path(key)?;
        if !path.exists() {
            return Ok(false);
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(PluginError::PathEscape(format!(
                "refusing to delete non-regular file for key '{key}'"
            )));
        }
        fs::remove_file(&path)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "decibell-plugins-storage-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crud_and_overwrite_quota() {
        let root = temp_dir("crud");
        let st = PluginStorage::new(root.clone(), "org.decibell.test", 100).unwrap();
        assert_eq!(st.read("missing").unwrap(), None);
        st.write("data.json", &[1u8; 60]).unwrap();
        assert_eq!(st.total_bytes(), 60);
        // Overwriting existing key accounts for reclaimed space.
        st.write("data.json", &[2u8; 80]).unwrap();
        assert_eq!(st.read("data.json").unwrap().unwrap().len(), 80);
        // Exceeding quota fails without clobbering existing key.
        assert!(matches!(
            st.write("other.json", &[3u8; 25]),
            Err(PluginError::StorageQuota(_))
        ));
        assert_eq!(st.read("data.json").unwrap().unwrap()[0], 2);
        assert!(st.delete("data.json").unwrap());
        assert!(!st.delete("data.json").unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_traversal_keys() {
        let root = temp_dir("trav");
        let st = PluginStorage::new(root.clone(), "org.decibell.test", 1024).unwrap();
        for bad in ["", ".", "..", "../secret", "a/b", "a\\b", "c:foo", "bad key"] {
            assert!(matches!(st.write(bad, b"x"), Err(PluginError::PathEscape(_))), "key={bad}");
            assert!(matches!(st.read(bad), Err(PluginError::PathEscape(_))), "key={bad}");
            assert!(matches!(st.delete(bad), Err(PluginError::PathEscape(_))), "key={bad}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
