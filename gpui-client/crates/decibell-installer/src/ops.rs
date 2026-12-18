//! Windows installation, update, uninstallation, registry, shortcut, and process-management
//! operations for `decibell-setup.exe` / `Uninstall Decibell.exe`.

use std::fs;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, MAX_PATH,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_MODE, OPEN_EXISTING,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemAlloc, CoTaskMemFree, IPersistFile,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs,
    FOLDERID_RoamingAppData, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, IShellItem, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    SIGDN_FILESYSPATH, ShellLink,
};
use windows::core::{HSTRING, Interface as _, PWSTR};

use crate::payload::{self, Trailer};

pub const PRODUCT_NAME: &str = "Decibell";
pub const DIR_NAME: &str = "Decibell Native";
pub const SHORTCUT_NAME: &str = "Decibell Native.lnk";
pub const UNINSTALLER_NAME: &str = "Uninstall Decibell.exe";
pub const APP_USER_MODEL_ID: &str = "com.decibell.native";

pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\DecibellNative";
pub const PROTOCOL_KEY: &str = r"Software\Classes\decibell";
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const STARTUP_APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
pub const RUN_VALUE_NAME: &str = "Decibell";

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub desktop_shortcut: bool,
    pub start_menu_shortcut: bool,
    pub start_on_boot: bool,
    pub is_update: bool,
    /// When true (interactive install), persists `start_on_boot` into `config.json` and updates
    /// `HKCU\...\Run` so unchecking startup overrides the client's default.
    pub apply_startup_pref: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            install_dir: default_install_dir(),
            desktop_shortcut: true,
            start_menu_shortcut: false,
            start_on_boot: true,
            is_update: false,
            apply_startup_pref: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    /// 0.0 ..= 1.0
    pub fraction: f32,
    pub detail: String,
}

/// Default per-user install location: `%LOCALAPPDATA%\Programs\Decibell Native`.
pub fn default_install_dir() -> PathBuf {
    known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Programs")
        .join(DIR_NAME)
}

pub fn roaming_profile_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_RoamingAppData)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .map(|p| p.join("decibell"))
}

pub fn local_cache_dir() -> Option<PathBuf> {
    known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .map(|p| p.join("Decibell"))
}

pub fn desktop_shortcut_path() -> Option<PathBuf> {
    known_folder(&FOLDERID_Desktop).map(|p| p.join(SHORTCUT_NAME))
}

pub fn start_menu_shortcut_path() -> Option<PathBuf> {
    known_folder(&FOLDERID_Programs).map(|p| p.join(SHORTCUT_NAME))
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// Reads the installed version from `HKCU\...\Uninstall\DecibellNative\DisplayVersion` if present.
pub fn installed_version() -> Option<String> {
    get_hkcu_string(UNINSTALL_KEY, "DisplayVersion").ok().flatten()
}

/// Returns true if `<install_dir>\decibell.exe` exists and is currently locked (running).
pub fn is_decibell_running(install_dir: &Path) -> bool {
    let exe = install_dir.join("decibell.exe");
    if !exe.exists() {
        return false;
    }
    !can_open_exclusive_write(&exe)
}

fn can_open_exclusive_write(path: &Path) -> bool {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let handle = CreateFileW(
            windows::core::PCWSTR(wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        match handle {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

/// Waits up to `timeout` for `<install_dir>\decibell.exe` to become writable.
pub fn wait_for_exit(install_dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_decibell_running(install_dir) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    !is_decibell_running(install_dir)
}

/// Terminates any `decibell.exe` process running from `install_dir` and waits for the binary
/// to unlock.
pub fn close_running_decibell(install_dir: &Path) -> bool {
    let target = normalize_cmp_path(&install_dir.join("decibell.exe"));
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snap, &mut entry).is_ok() {
                loop {
                    let name_end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&entry.szExeFile[..name_end]);
                    if exe_name.eq_ignore_ascii_case("decibell.exe") {
                        if let Ok(proc_h) = OpenProcess(
                            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                            false,
                            entry.th32ProcessID,
                        ) {
                            let mut buf = vec![0u16; MAX_PATH as usize * 4];
                            let mut len = buf.len() as u32;
                            if QueryFullProcessImageNameW(
                                proc_h,
                                PROCESS_NAME_WIN32,
                                PWSTR(buf.as_mut_ptr()),
                                &mut len,
                            )
                            .is_ok()
                            {
                                let proc_path = PathBuf::from(String::from_utf16_lossy(
                                    &buf[..len as usize],
                                ));
                                if normalize_cmp_path(&proc_path) == target {
                                    let _ = TerminateProcess(proc_h, 0);
                                    let _ = WaitForSingleObject(proc_h, 5000);
                                }
                            }
                            let _ = CloseHandle(proc_h);
                        }
                    }
                    if Process32NextW(snap, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
    }
    wait_for_exit(install_dir, Duration::from_secs(5))
}

fn normalize_cmp_path(p: &Path) -> String {
    crate::args::strip_verbatim_prefix(p)
        .to_string_lossy()
        .to_ascii_lowercase()
}

/// Normalizes a quoted command string stored in the Windows registry (e.g. `Run` or `decibell://`)
/// by stripping any legacy `\\?\` verbatim prefix inside the leading quoted executable path.
fn normalize_registry_cmd(cmd: &str) -> String {
    let trimmed = cmd.trim();
    if let Some(after_open) = trimmed.strip_prefix('"')
        && let Some(close) = after_open.find('"')
    {
        let exe = crate::args::strip_windows_verbatim_str(&after_open[..close]);
        let rest = &after_open[close + 1..];
        return format!("\"{exe}\"{rest}").to_ascii_lowercase();
    }
    crate::args::strip_windows_verbatim_str(trimmed).to_ascii_lowercase()
}

/// Runs the full installation or `/UPDATE` sequence, reporting progress via `on_progress`.
pub fn perform_install(
    self_exe: &Path,
    trailer: &Trailer,
    opts: &InstallOptions,
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<()> {
    let dir_buf = crate::args::strip_verbatim_prefix(&opts.install_dir);
    let dir = dir_buf.as_path();
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create install directory {}", dir.display()))?;

    // 1. `/UPDATE`: move every existing file/folder aside into `previous\` (Windows allows
    //    renaming a running image, and `decibell-release::apply` rolls back from `previous\`).
    if opts.is_update {
        on_progress(ProgressUpdate {
            fraction: 0.03,
            detail: "Backing up previous version…".into(),
        });
        stage_previous_for_update(dir)?;
    }

    // 2. Extract payload (maps 0.05 .. 0.85 of overall progress).
    payload::extract(self_exe, trailer, dir, |p| {
        let frac = if p.bytes_total > 0 {
            (p.bytes_done as f32 / p.bytes_total as f32).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let detail = if p.current_file.is_empty() {
            "Finishing extraction…".into()
        } else {
            format!("Extracting {}…", p.current_file)
        };
        on_progress(ProgressUpdate {
            fraction: 0.05 + frac * 0.78,
            detail,
        });
    })?;

    // 3. Write bare uninstaller stub (`Uninstall Decibell.exe`).
    on_progress(ProgressUpdate {
        fraction: 0.86,
        detail: "Writing uninstaller…".into(),
    });
    let uninstaller_path = dir.join(UNINSTALLER_NAME);
    payload::write_uninstaller_stub(self_exe, trailer, &uninstaller_path)?;

    // 4. Register `decibell://` protocol and Apps & Features entry.
    on_progress(ProgressUpdate {
        fraction: 0.90,
        detail: "Registering decibell:// protocol…".into(),
    });
    let exe_path = dir.join("decibell.exe");
    let exe_str = exe_path.to_string_lossy();
    let dir_str = dir.to_string_lossy();
    let uninst_str = uninstaller_path.to_string_lossy();

    set_hkcu_string(PROTOCOL_KEY, "", Some("URL:Decibell"))?;
    set_hkcu_string(PROTOCOL_KEY, "URL Protocol", Some(""))?;
    set_hkcu_string(
        &format!(r"{PROTOCOL_KEY}\DefaultIcon"),
        "",
        Some(&format!("\"{exe_str}\",0")),
    )?;
    set_hkcu_string(
        &format!(r"{PROTOCOL_KEY}\shell\open\command"),
        "",
        Some(&format!("\"{exe_str}\" \"%1\"")),
    )?;

    let size_kb = (trailer.total_uncompressed_bytes.saturating_add(1023) / 1024)
        .min(u32::MAX as u64) as u32;
    set_hkcu_string(UNINSTALL_KEY, "DisplayName", Some(PRODUCT_NAME))?;
    set_hkcu_string(UNINSTALL_KEY, "DisplayVersion", Some(&trailer.version))?;
    set_hkcu_string(UNINSTALL_KEY, "Publisher", Some(PRODUCT_NAME))?;
    set_hkcu_string(UNINSTALL_KEY, "DisplayIcon", Some(&format!("\"{exe_str}\",0")))?;
    set_hkcu_string(UNINSTALL_KEY, "InstallLocation", Some(&dir_str))?;
    set_hkcu_string(UNINSTALL_KEY, "UninstallString", Some(&format!("\"{uninst_str}\"")))?;
    set_hkcu_string(
        UNINSTALL_KEY,
        "QuietUninstallString",
        Some(&format!("\"{uninst_str}\" /S")),
    )?;
    set_hkcu_string(
        UNINSTALL_KEY,
        "URLInfoAbout",
        Some("https://github.com/sunkhan/decibell"),
    )?;
    set_hkcu_dword(UNINSTALL_KEY, "NoModify", 1)?;
    set_hkcu_dword(UNINSTALL_KEY, "NoRepair", 1)?;
    set_hkcu_dword(UNINSTALL_KEY, "EstimatedSize", size_kb)?;

    // 5. Shortcuts (with AppUserModelID for proper taskbar grouping/pinning).
    on_progress(ProgressUpdate {
        fraction: 0.94,
        detail: "Creating shortcuts…".into(),
    });
    if opts.is_update {
        // On auto-update, refresh whichever shortcuts already exist without adding new ones.
        if let Some(lnk) = desktop_shortcut_path().filter(|p| p.exists()) {
            let _ = create_shortcut(&lnk, &exe_path, APP_USER_MODEL_ID, PRODUCT_NAME);
        }
        if let Some(lnk) = start_menu_shortcut_path().filter(|p| p.exists()) {
            let _ = create_shortcut(&lnk, &exe_path, APP_USER_MODEL_ID, PRODUCT_NAME);
        }
    } else {
        if opts.desktop_shortcut
            && let Some(lnk) = desktop_shortcut_path()
        {
            create_shortcut(&lnk, &exe_path, APP_USER_MODEL_ID, PRODUCT_NAME)
                .with_context(|| format!("failed to create Desktop shortcut {}", lnk.display()))?;
        }
        if opts.start_menu_shortcut
            && let Some(lnk) = start_menu_shortcut_path()
        {
            create_shortcut(&lnk, &exe_path, APP_USER_MODEL_ID, PRODUCT_NAME)
                .with_context(|| format!("failed to create Start Menu shortcut {}", lnk.display()))?;
        }
    }

    // 6. Startup preference (interactive install overrides client default).
    if opts.apply_startup_pref && !opts.is_update {
        on_progress(ProgressUpdate {
            fraction: 0.98,
            detail: if opts.start_on_boot {
                "Enabling launch on Windows startup…".into()
            } else {
                "Saving startup preference…".into()
            },
        });
        apply_startup_preference(&exe_path, opts.start_on_boot)?;
    }

    on_progress(ProgressUpdate {
        fraction: 1.0,
        detail: "Installation complete.".into(),
    });
    Ok(())
}

fn stage_previous_for_update(install_dir: &Path) -> Result<()> {
    let previous = install_dir.join("previous");
    if previous.exists() {
        let _ = fs::remove_dir_all(&previous);
    }
    fs::create_dir_all(&previous)?;
    for entry in fs::read_dir(install_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.eq_ignore_ascii_case("previous") {
            continue;
        }
        fs::rename(entry.path(), previous.join(&name)).with_context(|| {
            format!(
                "failed to move {} into previous\\",
                entry.path().display()
            )
        })?;
    }
    Ok(())
}

/// Merges `"start_on_boot": enabled` into `config_path`, preserving all other JSON keys.
pub fn merge_start_on_boot_config(config_path: &Path, enabled: bool) -> Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut obj = match fs::read_to_string(config_path) {
        Ok(raw) => serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => serde_json::Map::new(),
    };
    obj.insert("start_on_boot".into(), serde_json::Value::Bool(enabled));
    let tmp = config_path.with_extension("json.tmp");
    let serialized = serde_json::to_string_pretty(&serde_json::Value::Object(obj))?;
    fs::write(&tmp, serialized)?;
    let _ = fs::remove_file(config_path);
    fs::rename(&tmp, config_path)?;
    Ok(())
}

/// Persists `start_on_boot` in `%APPDATA%\decibell\config.json` (preserving all other keys)
/// and syncs `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Decibell`.
pub fn apply_startup_preference(exe_path: &Path, enabled: bool) -> Result<()> {
    if let Some(profile) = roaming_profile_dir() {
        merge_start_on_boot_config(&profile.join("config.json"), enabled)?;
    }

    if enabled {
        let cmd = format!("\"{}\"", exe_path.display());
        set_hkcu_string(RUN_KEY, RUN_VALUE_NAME, Some(&cmd))?;
        let _ = delete_hkcu_value(STARTUP_APPROVED_KEY, RUN_VALUE_NAME);
    } else {
        let _ = delete_hkcu_value(RUN_KEY, RUN_VALUE_NAME);
    }
    Ok(())
}

/// Launches the installed `decibell.exe` detached.
pub fn launch_decibell(install_dir: &Path) -> Result<()> {
    let exe = install_dir.join("decibell.exe");
    Command::new(&exe)
        .current_dir(install_dir)
        .spawn()
        .with_context(|| format!("failed to launch {}", exe.display()))?;
    Ok(())
}

/// Relocates `Uninstall Decibell.exe` to `%TEMP%` so the running uninstaller can delete
/// `<install_dir>\Uninstall Decibell.exe` and `<install_dir>` itself.
pub fn relocate_uninstaller_to_temp(
    self_exe: &Path,
    install_dir: &Path,
    silent: bool,
    purge: bool,
) -> Result<()> {
    let temp = std::env::temp_dir().join(format!("decibell-uninstall-{}.exe", std::process::id()));
    fs::copy(self_exe, &temp)
        .with_context(|| format!("failed to copy uninstaller to {}", temp.display()))?;
    let mut cmd = Command::new(&temp);
    if silent {
        cmd.arg("/S");
    }
    if purge {
        cmd.arg("/PURGE");
    }
    let clean_install_dir = crate::args::strip_verbatim_prefix(install_dir);
    cmd.arg(format!("/UNINSTALL-STAGE={}", clean_install_dir.display()));
    cmd.spawn()
        .with_context(|| format!("failed to spawn relocated uninstaller {}", temp.display()))?;
    Ok(())
}

/// Schedules deletion of the temporary uninstaller executable in `%TEMP%` right after exit.
pub fn schedule_temp_self_delete(self_exe: &Path) {
    let temp_dir = std::env::temp_dir();
    if !normalize_cmp_path(self_exe).starts_with(&normalize_cmp_path(&temp_dir)) {
        return;
    }
    let path_str = self_exe.to_string_lossy();
    let script = format!("ping 127.0.0.1 -n 3 >NUL & del /F /Q \"{path_str}\"");
    let _ = Command::new("cmd.exe")
        .args(["/C", &script])
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn();
}

/// Performs uninstallation of `install_dir`.
pub fn perform_uninstall(
    install_dir: &Path,
    remove_user_data: bool,
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<()> {
    let install_dir = crate::args::strip_verbatim_prefix(install_dir);
    let install_dir = install_dir.as_path();
    on_progress(ProgressUpdate {
        fraction: 0.15,
        detail: "Removing shortcuts…".into(),
    });
    if let Some(lnk) = desktop_shortcut_path() {
        let _ = fs::remove_file(lnk);
    }
    if let Some(lnk) = start_menu_shortcut_path() {
        let _ = fs::remove_file(lnk);
    }

    on_progress(ProgressUpdate {
        fraction: 0.35,
        detail: "Cleaning up registry entries…".into(),
    });
    let exe_str = install_dir.join("decibell.exe").to_string_lossy().into_owned();
    let expected_run = format!("\"{exe_str}\"").to_ascii_lowercase();
    if get_hkcu_string(RUN_KEY, RUN_VALUE_NAME)
        .ok()
        .flatten()
        .is_some_and(|v| normalize_registry_cmd(&v) == expected_run)
    {
        let _ = delete_hkcu_value(RUN_KEY, RUN_VALUE_NAME);
        let _ = delete_hkcu_value(STARTUP_APPROVED_KEY, RUN_VALUE_NAME);
    }

    let expected_proto = format!("\"{exe_str}\" \"%1\"").to_ascii_lowercase();
    if get_hkcu_string(&format!(r"{PROTOCOL_KEY}\shell\open\command"), "")
        .ok()
        .flatten()
        .is_some_and(|v| normalize_registry_cmd(&v) == expected_proto)
    {
        let _ = delete_hkcu_tree(PROTOCOL_KEY);
    }
    let _ = delete_hkcu_tree(UNINSTALL_KEY);
    let _ = delete_hkcu_tree(r"Software\Classes\AppUserModelId\com.decibell.native");

    on_progress(ProgressUpdate {
        fraction: 0.60,
        detail: "Removing application files…".into(),
    });
    if install_dir.is_dir() {
        // Delete only known installed artifacts (safe even if user chose a shared folder).
        let _ = fs::remove_file(install_dir.join("decibell.exe"));
        let _ = fs::remove_file(install_dir.join(UNINSTALLER_NAME));
        if let Ok(entries) = fs::read_dir(install_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        for sub in ["resources", "licenses", "previous"] {
            let sub_path = install_dir.join(sub);
            if sub_path.exists() {
                let _ = fs::remove_dir_all(&sub_path);
            }
        }
        let _ = fs::remove_dir(install_dir);
    }

    if remove_user_data {
        on_progress(ProgressUpdate {
            fraction: 0.85,
            detail: "Removing local settings & cache…".into(),
        });
        if let Some(roaming) = roaming_profile_dir()
            && roaming.exists()
        {
            let _ = fs::remove_dir_all(&roaming);
        }
        if let Some(local) = local_cache_dir()
            && local.exists()
        {
            let _ = fs::remove_dir_all(&local);
        }
    }

    on_progress(ProgressUpdate {
        fraction: 1.0,
        detail: "Uninstall complete.".into(),
    });
    Ok(())
}

/// Opens the native Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
pub fn browse_for_folder(owner: HWND, initial: &Path) -> Option<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts: FILEOPENDIALOGOPTIONS = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let _ = dialog.SetTitle(&HSTRING::from("Select Install Folder"));
        if initial.is_dir() {
            let item: std::result::Result<IShellItem, _> =
                windows::Win32::UI::Shell::SHCreateItemFromParsingName(
                    &HSTRING::from(initial.as_os_str()),
                    None,
                );
            if let Ok(item) = item {
                let _ = dialog.SetFolder(&item);
            }
        }
        if dialog.Show(Some(owner)).is_err() {
            return None;
        }
        let result = dialog.GetResult().ok()?;
        let raw = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        path_str.map(|s| crate::args::strip_verbatim_prefix(Path::new(&s)))
    }
}

/// Creates a `.lnk` shortcut with `System.AppUserModel.ID` set.
pub fn create_shortcut(
    link: &Path,
    target: &Path,
    app_id: &str,
    description: &str,
) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shell_link.SetPath(&HSTRING::from(target.as_os_str()))?;
        if let Some(dir) = target.parent() {
            shell_link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        shell_link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
        shell_link.SetDescription(&HSTRING::from(description))?;

        let wide: Vec<u16> = app_id.encode_utf16().chain(std::iter::once(0)).collect();
        let buffer = CoTaskMemAlloc(wide.len() * 2) as *mut u16;
        if buffer.is_null() {
            bail!("CoTaskMemAlloc returned null");
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), buffer, wide.len());
        let mut value = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_LPWSTR,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 { pwszVal: PWSTR(buffer) },
                }),
            },
        };
        let store: IPropertyStore = shell_link.cast()?;
        let set = store
            .SetValue(&PKEY_AppUserModel_ID, &value)
            .and_then(|_| store.Commit());
        let _ = PropVariantClear(&mut value);
        set?;
        let file: IPersistFile = shell_link.cast()?;
        file.Save(&HSTRING::from(link.as_os_str()), true)?;
    }
    Ok(())
}

// ── Registry helpers (HKCU) ──────────────────────────────────────────────────

pub fn get_hkcu_string(subkey: &str, name: &str) -> windows::core::Result<Option<String>> {
    let mut hkey = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    open.ok()?;
    let res = query_reg_sz(hkey, name);
    let _ = unsafe { RegCloseKey(hkey) };
    res
}

fn query_reg_sz(hkey: HKEY, name: &str) -> windows::core::Result<Option<String>> {
    let name_h = HSTRING::from(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    let first = unsafe {
        RegQueryValueExW(hkey, &name_h, None, Some(&mut kind), None, Some(&mut size))
    };
    if first == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    first.ok()?;
    if kind != REG_SZ || size == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; size as usize];
    unsafe {
        RegQueryValueExW(
            hkey,
            &name_h,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    }
    .ok()?;
    let units: Vec<u16> = buf[..size as usize]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&units)))
}

pub fn set_hkcu_string(subkey: &str, name: &str, value: Option<&str>) -> windows::core::Result<()> {
    let Some(val) = value else {
        return delete_hkcu_value(subkey, name);
    };
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()?;
    let wide: Vec<u16> = val.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes: Vec<u8> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
    let write = unsafe { RegSetValueExW(hkey, &HSTRING::from(name), None, REG_SZ, Some(&bytes)) };
    let _ = unsafe { RegCloseKey(hkey) };
    write.ok()
}

pub fn set_hkcu_dword(subkey: &str, name: &str, value: u32) -> windows::core::Result<()> {
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()?;
    let bytes = value.to_le_bytes();
    let write = unsafe { RegSetValueExW(hkey, &HSTRING::from(name), None, REG_DWORD, Some(&bytes)) };
    let _ = unsafe { RegCloseKey(hkey) };
    write.ok()
}

pub fn delete_hkcu_value(subkey: &str, name: &str) -> windows::core::Result<()> {
    let mut hkey = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            None,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    open.ok()?;
    let del = unsafe { RegDeleteValueW(hkey, &HSTRING::from(name)) };
    let _ = unsafe { RegCloseKey(hkey) };
    if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        del.ok()
    }
}

pub fn delete_hkcu_tree(subkey: &str) -> windows::core::Result<()> {
    let res = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(subkey)) };
    if res == ERROR_SUCCESS || res == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        res.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_start_on_boot_preserves_existing_keys_and_overrides_default() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("decibell").join("config.json");

        // Fresh install with startup unchecked creates config.json with start_on_boot: false.
        merge_start_on_boot_config(&cfg, false).unwrap();
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(v["start_on_boot"], serde_json::Value::Bool(false));

        // Existing keys are preserved when updating start_on_boot.
        fs::write(&cfg, r#"{"theme":"pure-black","stream_volume":150,"start_on_boot":true}"#).unwrap();
        merge_start_on_boot_config(&cfg, false).unwrap();
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(v["theme"], "pure-black");
        assert_eq!(v["stream_volume"], 150);
        assert_eq!(v["start_on_boot"], false);
    }

    #[test]
    fn update_staging_moves_existing_files_into_previous() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("decibell.exe"), b"old-exe").unwrap();
        fs::create_dir_all(dir.join("resources")).unwrap();
        fs::write(dir.join("resources/install.json"), b"old").unwrap();

        stage_previous_for_update(dir).unwrap();
        assert!(!dir.join("decibell.exe").exists());
        assert_eq!(fs::read(dir.join("previous/decibell.exe")).unwrap(), b"old-exe");
        assert_eq!(fs::read(dir.join("previous/resources/install.json")).unwrap(), b"old");
    }

    #[test]
    fn normalize_registry_cmd_matches_legacy_verbatim_entries() {
        let clean_run = r#""C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe""#;
        let legacy_run = r#""\\?\C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe""#;
        assert_eq!(normalize_registry_cmd(legacy_run), clean_run.to_ascii_lowercase());

        let clean_proto = r#""C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe" "%1""#;
        let legacy_proto = r#""\\?\C:\Users\Alice\AppData\Local\Programs\Decibell Native\decibell.exe" "%1""#;
        assert_eq!(normalize_registry_cmd(legacy_proto), clean_proto.to_ascii_lowercase());
    }
}
