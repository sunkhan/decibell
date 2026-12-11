//! Windows pieces: the Start menu shortcut with the app's AppUserModelID (written for the
//! installer, which has no way of its own to set that property) and setting the process's own
//! AppUserModelID at start. Written against `windows` 0.62.2 (the version GPUI's Windows platform
//! uses), compiled by the Windows checks only.

use std::path::Path;

use windows::core::HSTRING;

/// Creates (or replaces) the shortcut `link` to `target` carrying `app_id` as its
/// `System.AppUserModel.ID`, so the taskbar groups and pins the running window (which sets the
/// same id at start) with it. The installer runs `decibell.exe --create-shortcut <link>`.
pub fn create_shortcut(link: &Path, target: &Path, app_id: &str, description: &str) -> windows::core::Result<()> {
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, IPersistFile};
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface as _, PWSTR};

    // SAFETY: COM is initialised on this thread before any COM call; every pointer passed lives
    // across its call; the PROPVARIANT's string is CoTaskMemAlloc'd, as PropVariantClear frees it.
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
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY));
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
        let set = store.SetValue(&PKEY_AppUserModel_ID, &value).and_then(|_| store.Commit());
        let _ = PropVariantClear(&mut value);
        set?;
        let file: IPersistFile = shell_link.cast()?;
        file.Save(&HSTRING::from(link.as_os_str()), true)?;
    }
    Ok(())
}

/// Sets this process's AppUserModelID (the same id as the Start menu shortcut's).
pub fn set_app_user_model_id(app_id: &str) {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    // SAFETY: a valid, NUL-terminated wide string for the call's duration.
    if let Err(e) = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(app_id)) } {
        log::warn!("[install] AppUserModelID: {e}");
    }
}
