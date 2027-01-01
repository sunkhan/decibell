//! "Start Decibell when computer starts" (OS login autostart).
//!
//! - **Windows**: writes or removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value
//!   `"Decibell"` pointing to the quoted executable path.
//! - **Linux**: writes or removes `$XDG_CONFIG_HOME/autostart/decibell.desktop` (falling back to
//!   `$HOME/.config/autostart/decibell.desktop`), preferring `$APPIMAGE` when running from an
//!   AppImage so the entry survives reboots.
//! - **macOS**: writes or removes `~/Library/LaunchAgents/com.decibell.native.plist` atomically,
//!   launching via `/usr/bin/open -a <bundle.app>` when running from an `.app` bundle or the
//!   executable directly for bare binaries.
//!
//! Only touches the OS registration when `manage_os` is true (shipped builds, not self-tests or
//! development runs unless opted in via `DECIBELL_DEV_AUTOSTART=real`) and only after
//! `Settings::is_loaded()` so a saved `false` is never briefly overridden by the default `true`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use decibell_model::Model;
use gpui::{App, Subscription};

/// Windows Run key and value name.
#[cfg(windows)]
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows Task Manager / Settings → Startup approval overrides for `HKCU\...\Run`.
#[cfg(windows)]
pub const WINDOWS_STARTUP_APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
#[cfg(windows)]
pub const WINDOWS_RUN_VALUE: &str = "Decibell";

/// Linux XDG autostart file name.
pub const DESKTOP_FILE_NAME: &str = "decibell.desktop";

/// macOS LaunchAgent label and plist file name.
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "com.decibell.native";
pub const MACOS_PLIST_FILE_NAME: &str = "com.decibell.native.plist";

#[derive(Default)]
struct State {
    manage_os: bool,
    last_applied: Option<bool>,
}

/// Handle to the installed autostart watcher so a trial-started update can activate OS
/// registration once its first frame has been accepted by the supervising previous version.
#[derive(Clone)]
pub(crate) struct Controller {
    state: Rc<RefCell<State>>,
}

impl Controller {
    /// Activates OS autostart registration and immediately syncs the currently loaded setting.
    pub(crate) fn enable_os(&self, cx: &App) {
        let mut st = self.state.borrow_mut();
        if st.manage_os {
            return;
        }
        st.manage_os = true;
        let Some(model) = cx.try_global::<Model>() else {
            return;
        };
        let s = model.settings.read(cx);
        if !s.is_loaded() {
            return;
        }
        let enabled = s.get().start_on_boot;
        st.last_applied = Some(enabled);
        drop(st);
        apply_setting(true, enabled, false);
    }
}

/// Watches `model.settings` and keeps the OS login-autostart entry in sync with `start_on_boot`.
pub(crate) fn install(manage_os: bool, cx: &mut App) -> (Controller, Option<Subscription>) {
    let state = Rc::new(RefCell::new(State { manage_os, last_applied: None }));
    let controller = Controller { state: state.clone() };
    let Some(model) = cx.try_global::<Model>().cloned() else {
        return (controller, None);
    };

    if model.settings.read(cx).is_loaded() {
        let enabled = model.settings.read(cx).get().start_on_boot;
        state.borrow_mut().last_applied = Some(enabled);
        apply_setting(manage_os, enabled, false);
    }

    let sub = cx.observe(&model.settings, move |settings, cx| {
        let s = settings.read(cx);
        if !s.is_loaded() {
            return;
        }
        let enabled = s.get().start_on_boot;
        let (manage_os, explicit_enable) = {
            let mut st = state.borrow_mut();
            if st.last_applied == Some(enabled) {
                return;
            }
            let explicit_enable = st.last_applied == Some(false) && enabled;
            st.last_applied = Some(enabled);
            (st.manage_os, explicit_enable)
        };
        apply_setting(manage_os, enabled, explicit_enable);
    });
    (controller, Some(sub))
}

fn apply_setting(manage_os: bool, enabled: bool, explicit_enable: bool) {
    crate::marker(format_args!(
        "autostart {} (os={})",
        if enabled { "on" } else { "off" },
        if manage_os { "managed" } else { "skipped" }
    ));
    if !manage_os {
        log::debug!(
            "[autostart] development/test/trial run: skipping OS registration (start_on_boot={enabled})"
        );
        return;
    }
    if let Err(e) = sync_os(enabled, explicit_enable) {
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
fn sync_os(enabled: bool, explicit_enable: bool) -> anyhow::Result<()> {
    let cmd = if enabled {
        let exe = launch_executable()?;
        Some(format_windows_run_command(&exe))
    } else {
        None
    };
    crate::win32::set_hkcu_string(WINDOWS_RUN_SUBKEY, WINDOWS_RUN_VALUE, cmd.as_deref())?;
    if explicit_enable {
        // If the user previously disabled Decibell in Windows Task Manager / Startup Apps and
        // now explicitly toggled autostart back ON inside Decibell, clear any stale disabled
        // StartupApproved override so Windows actually launches it at next login.
        let _ = crate::win32::delete_hkcu_value(WINDOWS_STARTUP_APPROVED_SUBKEY, WINDOWS_RUN_VALUE);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn sync_os(enabled: bool, _explicit_enable: bool) -> anyhow::Result<()> {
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

/// If `exe` lives inside a macOS `.app` bundle (`…/Decibell.app/Contents/MacOS/<bin>`), returns
/// the enclosing `….app` directory.
pub fn macos_app_bundle_root(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    if bundle_dir.extension()?.to_str()? != "app" {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

fn escape_plist_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Formats the macOS LaunchAgent XML property list for `exe` (using `/usr/bin/open -a <bundle>`
/// when `exe` is inside a `.app` bundle, or launching `exe` directly for bare binaries).
pub fn format_macos_launch_agent_plist(exe: &Path) -> String {
    let args = match macos_app_bundle_root(exe) {
        Some(bundle) => vec![
            "/usr/bin/open".to_string(),
            "-a".to_string(),
            bundle.to_string_lossy().into_owned(),
        ],
        None => vec![exe.to_string_lossy().into_owned()],
    };
    let mut args_xml = String::new();
    for arg in &args {
        args_xml.push_str("        <string>");
        args_xml.push_str(&escape_plist_xml(arg));
        args_xml.push_str("</string>\n");
    }
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
            "    <key>Label</key>\n",
            "    <string>{label}</string>\n",
            "    <key>ProgramArguments</key>\n",
            "    <array>\n",
            "{args_xml}",
            "    </array>\n",
            "    <key>RunAtLoad</key>\n",
            "    <true/>\n",
            "    <key>ProcessType</key>\n",
            "    <string>Interactive</string>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        label = MACOS_LAUNCH_AGENT_LABEL,
        args_xml = args_xml,
    )
}

/// Atomically writes or removes `com.decibell.native.plist` inside `agents_dir`.
pub fn sync_macos_plist(agents_dir: &Path, exe: &Path, enabled: bool) -> anyhow::Result<()> {
    let path = agents_dir.join(MACOS_PLIST_FILE_NAME);
    if enabled {
        let desired = format_macos_launch_agent_plist(exe);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(desired.as_str()) {
            return Ok(());
        }
        std::fs::create_dir_all(agents_dir)?;
        let tmp = agents_dir.join(format!("{MACOS_PLIST_FILE_NAME}.tmp"));
        std::fs::write(&tmp, desired)?;
        std::fs::rename(&tmp, &path)?;
    } else if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn sync_os(enabled: bool, _explicit_enable: bool) -> anyhow::Result<()> {
    let dir = macos_launch_agents_dir()?;
    let exe = launch_executable()?;
    sync_macos_plist(&dir, &exe, enabled)
}

#[cfg(target_os = "macos")]
fn macos_launch_agents_dir() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join("Library").join("LaunchAgents"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "freebsd", target_os = "macos")))]
fn sync_os(_enabled: bool, _explicit_enable: bool) -> anyhow::Result<()> {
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

    #[test]
    fn macos_plist_round_trips_for_app_bundle_and_bare_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bundle_exe = Path::new("/Applications/Decibell.app/Contents/MacOS/decibell");

        sync_macos_plist(dir.path(), bundle_exe, true).unwrap();
        let file = dir.path().join(MACOS_PLIST_FILE_NAME);
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.contains("<string>com.decibell.native</string>"));
        assert!(content.contains("<string>/usr/bin/open</string>"));
        assert!(content.contains("<string>-a</string>"));
        assert!(content.contains("<string>/Applications/Decibell.app</string>"));
        assert!(content.contains("<key>RunAtLoad</key>\n    <true/>"));

        // Second sync with identical content is a no-op.
        sync_macos_plist(dir.path(), bundle_exe, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), content);

        // Bare binary launches directly without `/usr/bin/open`.
        let bare_exe = Path::new("/usr/local/bin/decibell");
        sync_macos_plist(dir.path(), bare_exe, true).unwrap();
        let bare_content = std::fs::read_to_string(&file).unwrap();
        assert!(!bare_content.contains("/usr/bin/open"));
        assert!(bare_content.contains("<string>/usr/local/bin/decibell</string>"));

        // Disabling removes the plist cleanly, and repeating succeeds.
        sync_macos_plist(dir.path(), bare_exe, false).unwrap();
        assert!(!file.exists());
        sync_macos_plist(dir.path(), bare_exe, false).unwrap();
    }

    #[test]
    fn macos_plist_escapes_xml_characters() {
        let exe = Path::new("/Users/me/A & B <Apps>/Decibell 'Test'.app/Contents/MacOS/decibell");
        let content = format_macos_launch_agent_plist(exe);
        assert!(content.contains(
            "<string>/Users/me/A &amp; B &lt;Apps&gt;/Decibell &apos;Test&apos;.app</string>"
        ));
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
