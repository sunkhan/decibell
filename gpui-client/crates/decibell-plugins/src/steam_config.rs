//! Consented, containment-verified Steam game config file writer/remover.
//!
//! Never writes directly on behalf of a plugin: `prepare_steam_config_request`
//! validates capability allow-list, relative path cleanliness, and canonical
//! containment inside the Steam app directory; the host displays the exact
//! destination path and file contents for explicit user consent before calling
//! `apply_confirmed_steam_config`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::PluginError;
use crate::manifest::{is_clean_relative_path, SteamGameConfigCap};
use crate::schema::{SteamConfigOp, SteamConfigRequestPayload};

/// Host-provided lookup (wired to `decibell_core::activity::steam::SteamIndex`).
pub type SteamAppLocator = Arc<dyn Fn(u32) -> Option<PathBuf> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct ValidatedSteamConfigRequest {
    pub plugin_id: String,
    pub app_id: u32,
    pub relative_path: String,
    pub app_root: PathBuf,
    pub destination_path: PathBuf,
    pub op: SteamConfigOp,
}

fn verify_containment(app_root: &Path, relative_path: &str) -> Result<PathBuf, PluginError> {
    if !is_clean_relative_path(relative_path) {
        return Err(PluginError::PathEscape(format!(
            "invalid relative path: '{relative_path}'"
        )));
    }
    let canonical_root = fs::canonicalize(app_root)
        .map_err(|e| PluginError::PathEscape(format!("failed to canonicalize app root: {e}")))?;

    let mut dest = canonical_root.clone();
    for seg in relative_path.split('/') {
        dest.push(seg);
        // Reject any existing symlink component along the path.
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if meta.file_type().is_symlink() {
                return Err(PluginError::PathEscape(format!(
                    "refusing symlink component at '{}'",
                    dest.display()
                )));
            }
        }
    }

    // Canonicalize the deepest existing ancestor and verify containment.
    let mut ancestor = dest.as_path();
    while !ancestor.exists() {
        let Some(parent) = ancestor.parent() else {
            return Err(PluginError::PathEscape("no existing ancestor".into()));
        };
        ancestor = parent;
    }
    let canonical_ancestor = fs::canonicalize(ancestor)
        .map_err(|e| PluginError::PathEscape(format!("failed to canonicalize ancestor: {e}")))?;
    if !canonical_ancestor.starts_with(&canonical_root) {
        return Err(PluginError::PathEscape(format!(
            "path '{}' escapes app root '{}'",
            canonical_ancestor.display(),
            canonical_root.display()
        )));
    }
    Ok(dest)
}

/// Validates a plugin's Steam config request and returns a concrete request
/// ready for explicit user confirmation.
pub fn prepare_steam_config_request(
    plugin_id: &str,
    cap: Option<&SteamGameConfigCap>,
    locator: &SteamAppLocator,
    req: SteamConfigRequestPayload,
) -> Result<ValidatedSteamConfigRequest, PluginError> {
    let cap = cap.ok_or_else(|| {
        PluginError::CapabilityDenied("steam_game_config capability not granted".into())
    })?;
    if req.app_id != cap.app_id {
        return Err(PluginError::CapabilityDenied(format!(
            "steam app_id {} does not match allowed app_id {}",
            req.app_id, cap.app_id
        )));
    }
    if !cap.allowed_paths.iter().any(|p| p == &req.relative_path) {
        return Err(PluginError::CapabilityDenied(format!(
            "path '{}' is not listed in capabilities.steam_game_config.allowed_paths",
            req.relative_path
        )));
    }
    let app_root = locator(req.app_id).ok_or_else(|| {
        PluginError::Io(format!("Steam app {} install directory not found", req.app_id))
    })?;
    let destination_path = verify_containment(&app_root, &req.relative_path)?;
    Ok(ValidatedSteamConfigRequest {
        plugin_id: plugin_id.to_string(),
        app_id: req.app_id,
        relative_path: req.relative_path,
        app_root,
        destination_path,
        op: req.op,
    })
}

/// Executes a Steam config operation **after** the user has explicitly consented.
/// Re-verifies canonical containment right before touching disk.
pub fn apply_confirmed_steam_config(req: &ValidatedSteamConfigRequest) -> Result<(), PluginError> {
    let dest = verify_containment(&req.app_root, &req.relative_path)?;
    match &req.op {
        SteamConfigOp::Write { content } => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            // Verify again after directory creation.
            let dest = verify_containment(&req.app_root, &req.relative_path)?;
            let parent = dest
                .parent()
                .ok_or_else(|| PluginError::PathEscape("missing parent directory".into()))?;
            let tmp = parent.join(format!(".decibell-cfg.tmp.{}", std::process::id()));
            fs::write(&tmp, content.as_bytes())?;
            if let Err(err) = fs::rename(&tmp, &dest) {
                let _ = fs::remove_file(&tmp);
                return Err(PluginError::Io(err.to_string()));
            }
            Ok(())
        }
        SteamConfigOp::Remove => {
            if !dest.exists() {
                return Ok(());
            }
            let meta = fs::symlink_metadata(&dest)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(PluginError::PathEscape(
                    "refusing to remove non-regular file".into(),
                ));
            }
            fs::remove_file(&dest)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "decibell-plugins-steam-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_writes_and_removes_inside_app_root() {
        let app_root = temp_root("happy");
        let locator: SteamAppLocator = Arc::new(move |id| (id == 570).then(|| app_root.clone()));
        let rel = "game/dota/cfg/gamestate_integration/gamestate_integration_decibell.cfg";
        let cap = SteamGameConfigCap {
            app_id: 570,
            allowed_paths: vec![rel.into()],
        };

        let req = prepare_steam_config_request(
            "org.decibell.dota2-tooltips",
            Some(&cap),
            &locator,
            SteamConfigRequestPayload {
                app_id: 570,
                relative_path: rel.into(),
                op: SteamConfigOp::Write {
                    content: "\"test\" {}".into(),
                },
            },
        )
        .expect("prepare");
        apply_confirmed_steam_config(&req).expect("write");
        assert_eq!(fs::read_to_string(&req.destination_path).unwrap(), "\"test\" {}");

        let rm = prepare_steam_config_request(
            "org.decibell.dota2-tooltips",
            Some(&cap),
            &locator,
            SteamConfigRequestPayload {
                app_id: 570,
                relative_path: rel.into(),
                op: SteamConfigOp::Remove,
            },
        )
        .expect("prepare remove");
        apply_confirmed_steam_config(&rm).expect("remove");
        assert!(!rm.destination_path.exists());
        let _ = fs::remove_dir_all(&rm.app_root);
    }

    #[test]
    fn rejects_wrong_app_unlisted_path_and_traversal() {
        let app_root = temp_root("deny");
        let root_clone = app_root.clone();
        let locator: SteamAppLocator = Arc::new(move |_| Some(root_clone.clone()));
        let cap = SteamGameConfigCap {
            app_id: 570,
            allowed_paths: vec!["game/dota/cfg/ok.cfg".into()],
        };

        assert!(matches!(
            prepare_steam_config_request(
                "org.decibell.test",
                Some(&cap),
                &locator,
                SteamConfigRequestPayload {
                    app_id: 730,
                    relative_path: "game/dota/cfg/ok.cfg".into(),
                    op: SteamConfigOp::Remove,
                },
            ),
            Err(PluginError::CapabilityDenied(_))
        ));
        assert!(matches!(
            prepare_steam_config_request(
                "org.decibell.test",
                Some(&cap),
                &locator,
                SteamConfigRequestPayload {
                    app_id: 570,
                    relative_path: "game/dota/cfg/other.cfg".into(),
                    op: SteamConfigOp::Remove,
                },
            ),
            Err(PluginError::CapabilityDenied(_))
        ));
        assert!(matches!(
            verify_containment(&app_root, "../outside.cfg"),
            Err(PluginError::PathEscape(_))
        ));
        let _ = fs::remove_dir_all(&app_root);
    }

    #[test]
    fn rejects_symlink_escape_if_supported_by_os() {
        let app_root = temp_root("sym-app");
        let outside = temp_root("sym-outside");
        let link = app_root.join("cfglink");
        let created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(&outside, &link).is_ok()
            }
        };
        if created {
            assert!(matches!(
                verify_containment(&app_root, "cfglink/escape.cfg"),
                Err(PluginError::PathEscape(_))
            ));
        }
        let _ = fs::remove_dir_all(&app_root);
        let _ = fs::remove_dir_all(&outside);
    }
}
