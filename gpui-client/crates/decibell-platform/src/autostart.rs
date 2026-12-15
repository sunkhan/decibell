//! "Start Decibell when computer starts" (OS login autostart).
//!
//! - **Windows**: writes or removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value
//!   `"Decibell"` pointing to the quoted executable path.
//! - **Linux**: writes or removes `$XDG_CONFIG_HOME/autostart/decibell.desktop` (falling back to
//!   `$HOME/.config/autostart/decibell.desktop`), preferring `$APPIMAGE` when running from an
//!   AppImage so the entry survives reboots.
//!
//! Only touches the OS registration when `manage_os` is true (shipped builds, not self-tests or
//! development runs unless opted in via `DECIBELL_DEV_AUTOSTART=real`) and only after
//! `Settings::is_loaded()` so a saved `false` is never briefly overridden by the default `true`.

use std::path::{Path, PathBuf};

use decibell_model::Model;
use gpui::{App, Subscription};

/// Windows Run key and value name.
#[cfg(windows)]
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
pub const WINDOWS_RUN_VALUE: &str = "Decibell";

/// Linux XDG autostart file name.
pub const DESKTOP_FILE_NAME: &str = "decibell.desktop";

/// Watches `model.settings` and keeps the OS login-autostart entry in sync with `start_on_boot`.
pub(crate) fn install(manage_os: bool, cx: &mut App) -> Option<Subscription> {
    let model = cx.try_global::<Model>()?.clone();
    let mut last_applied: Option<bool> = None;

    if model.settings.read(cx).is_loaded() {
        let enabled = model.settings.read(cx).get().start_on_boot;
        apply_setting(manage_os, enabled);
        last_applied = Some(enabled);
    }

    Some(cx.observe(&model.settings, move |settings, cx| {
        let s = settings.read(cx);
        if !s.is_loaded() {
            return;
        }
        let enabled = s.get().start_on_boot;
        if last_applied == Some(enabled) {
            return;
        }
        last_applied = Some(enabled);
        apply_setting(manage_os, enabled);
    }))
}

fn apply_setting(manage_os: bool, enabled: bool) {
    crate::marker(format_args!(
        "autostart {} (os={})",
        if enabled { "on" } else { "off" },
        if manage_os { "managed" } else { "skipped" }
    ));
    if !manage_os {
        log::debug!(
            "[autostart] development/test run: skipping OS registration (start_on_boot={enabled})"
        );
        return;
    }
    if let Err(e) = sync_os(enabled) {
        log::warn!("[autostart] failed to update OS autostart (enabled={enabled}): {e:#}");
    }
}

/// Resolves the executable path that should be launched at login.
///
/// On Linux AppImage, `$APPIMAGE` holds the persistent image path (whereas `current_exe()` points
/// into the ephemeral FUSE mount under `/tmp/.mount_*`). On Windows, strips any `\\?\` extended
/// path prefix if present.
pub fn launch_executable() -> anyhow::Result<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(appimage));
    }
    let exe = std::env::current_exe()?;
    Ok(normalize_exe_path(exe))
}

fn normalize_exe_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = path.to_str()
        && let Some(stripped) = s.strip_prefix(r"\\?\")
    {
        return PathBuf::from(stripped);
    }
    path
}

/// Formats the Windows `HKCU\...\Run` command line for `exe`.
pub fn format_windows_run_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Formats the XDG `.desktop` entry contents for `exe`.
pub fn format_desktop_entry(exe: &Path) -> String {
    let exec = escape_desktop_exec_arg(&exe.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Decibell\n\
         Comment=Decentralized game chat\n\
         Exec={exec}\n\
         Icon=decibell\n\
         Terminal=false\n\
         StartupWMClass=decibell\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Escapes a single argument for a Desktop Entry `Exec=` value per the FreeDesktop specification.
fn escape_desktop_exec_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' | '"' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Writes or removes `decibell.desktop` inside `autostart_dir`.
pub fn sync_desktop_file(autostart_dir: &Path, exe: &Path, enabled: bool) -> anyhow::Result<()> {
    let path = autostart_dir.join(DESKTOP_FILE_NAME);
    if enabled {
        let desired = format_desktop_entry(exe);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(desired.as_str()) {
            return Ok(());
        }
        std::fs::create_dir_all(autostart_dir)?;
        let tmp = autostart_dir.join(format!("{DESKTOP_FILE_NAME}.tmp"));
        std::fs::write(&tmp, desired)?;
        std::fs::rename(&tmp, &path)?;
    } else if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}

#[cfg(windows)]
fn sync_os(enabled: bool) -> anyhow::Result<()> {
    let cmd = if enabled {
        let exe = launch_executable()?;
        Some(format_windows_run_command(&exe))
    } else {
        None
    };
    crate::win32::set_hkcu_string(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE, cmd.as_deref())?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn sync_os(enabled: bool) -> anyhow::Result<()> {
    let dir = linux_autostart_dir()?;
    let exe = launch_executable()?;
    sync_desktop_file(&dir, &exe, enabled)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn linux_autostart_dir() -> anyhow::Result<PathBuf> {
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(config).join("autostart"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    Ok(PathBuf::from(home).join(".config").join("autostart"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd")))]
fn sync_os(_enabled: bool) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_windows_run_command_with_quotes() {
        let path = Path::new(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe");
        assert_eq!(
            format_windows_run_command(path),
            r#""C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe""#
        );
    }

    #[test]
    fn desktop_entry_round_trips_and_removes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let exe = Path::new("/opt/Decibell Native/decibell");

        sync_desktop_file(dir.path(), exe, true).unwrap();
        let file = dir.path().join(DESKTOP_FILE_NAME);
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.contains("Exec=\"/opt/Decibell Native/decibell\"\n"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true\n"));

        // Second sync with same content is a no-op.
        sync_desktop_file(dir.path(), exe, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), content);

        // Disabling removes the file, and repeating removal succeeds.
        sync_desktop_file(dir.path(), exe, false).unwrap();
        assert!(!file.exists());
        sync_desktop_file(dir.path(), exe, false).unwrap();
    }

    #[test]
    fn desktop_entry_escapes_special_characters() {
        let exe = Path::new(r#"/home/u/My "App" $100%`x`/decibell"#);
        let content = format_desktop_entry(exe);
        assert!(content.contains(r#"Exec="/home/u/My \"App\" \$100%%\`x\`/decibell""#));
    }

    #[cfg(windows)]
    #[test]
    fn hkcu_registry_round_trip_under_isolated_test_key() {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
        use windows::core::HSTRING;

        let subkey = format!(r"Software\DecibellTest\Autostart_{}", std::process::id());
        let name = "DecibellTestEntry";
        let cmd = r#""C:\Program Files\Decibell\decibell.exe""#;

        // Clean slate.
        assert_eq!(crate::win32::get_hkcu_string(&subkey, name).unwrap(), None);

        // Enable writes the quoted command.
        crate::win32::set_hkcu_string(&subkey, name, Some(cmd)).unwrap();
        assert_eq!(crate::win32::get_hkcu_string(&subkey, name).unwrap().as_deref(), Some(cmd));

        // Idempotent re-enable.
        crate::win32::set_hkcu_string(&subkey, name, Some(cmd)).unwrap();
        assert_eq!(crate::win32::get_hkcu_string(&subkey, name).unwrap().as_deref(), Some(cmd));

        // Disable removes the value cleanly.
        crate::win32::set_hkcu_string(&subkey, name, None).unwrap();
        assert_eq!(crate::win32::get_hkcu_string(&subkey, name).unwrap(), None);

        // Repeating disable when absent is a no-op.
        crate::win32::set_hkcu_string(&subkey, name, None).unwrap();

        // Clean up the temporary test key tree.
        let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(r"Software\DecibellTest")) };
    }
}
