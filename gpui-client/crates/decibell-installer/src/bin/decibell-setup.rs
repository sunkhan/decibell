//! `decibell-setup.exe` — Windows native installer & uninstaller for Decibell.
//!
//! - When packed with a trailing `DECIBELL_SFX_V01` payload: runs in **Installer** mode.
//! - When copied without payload (`Uninstall Decibell.exe`): runs in **Uninstaller** mode.
//! - Supports NSIS-compatible `/S`, `/UPDATE`, `/D=<dir>`, `/PURGE`, plus `--preview-installer`
//!   and `--preview-uninstaller`.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("decibell-setup is a Windows-only binary.");
    ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> ExitCode {
    use decibell_installer::args::parse_windows_cmdline;
    use windows::Win32::System::Environment::GetCommandLineW;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{HSTRING, w};

    let cmdline = unsafe { GetCommandLineW().to_string().unwrap_or_default() };
    let args = parse_windows_cmdline(&cmdline);
    let interactive = !args.silent && !args.update;

    let show_error = |msg: &str| {
        eprintln!("decibell-setup: {msg}");
        if interactive {
            unsafe {
                let _ = MessageBoxW(
                    None,
                    &HSTRING::from(msg),
                    w!("Decibell Setup"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    };

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_windows(args))) {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(e)) => {
            show_error(&format!("{e:#}"));
            ExitCode::FAILURE
        }
        Err(payload) => {
            let panic_msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unexpected internal error");
            show_error(&format!("Decibell Setup encountered an unexpected error:\n\n{panic_msg}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run_windows(args: decibell_installer::args::SetupArgs) -> anyhow::Result<()> {
    use std::path::PathBuf;
    use std::time::Duration;

    use anyhow::Context as _;
    use decibell_installer::args::PreviewMode;
    use decibell_installer::ops::{self, InstallOptions};
    use decibell_installer::payload::{self, Trailer};
    use decibell_installer::ui::{self, UiLaunchMode};

    let self_exe = std::env::current_exe().context("failed to resolve current_exe")?;

    // Interactive preview modes (for visual verification without touching disk/registry).
    if let Some(preview) = args.preview_mode {
        return match preview {
            PreviewMode::Installer => ui::run(UiLaunchMode::Install {
                self_exe,
                trailer: Trailer {
                    payload_offset: 0,
                    payload_len: 0,
                    total_uncompressed_bytes: 115 * 1024 * 1024,
                    file_count: 14,
                    version: decibell_installer::BUILD_VERSION.into(),
                },
                initial_dir: args.install_dir.unwrap_or_else(ops::default_install_dir),
                preview_only: true,
            }),
            PreviewMode::Uninstaller => ui::run(UiLaunchMode::Uninstall {
                install_dir: args.install_dir.unwrap_or_else(ops::default_install_dir),
                version: ops::installed_version()
                    .unwrap_or_else(|| decibell_installer::BUILD_VERSION.into()),
                preview_only: true,
            }),
        };
    }

    // Check if an installer payload is attached to our executable.
    if let Some(trailer) = payload::read_trailer(&self_exe)? {
        let install_dir = args.install_dir.unwrap_or_else(ops::default_install_dir);

        if args.silent || args.update {
            if !args.update && !ops::wait_for_exit(&install_dir, Duration::from_secs(30)) {
                anyhow::bail!("Decibell is still running in {}", install_dir.display());
            }
            let opts = InstallOptions {
                install_dir,
                desktop_shortcut: true,
                start_menu_shortcut: false,
                start_on_boot: true,
                is_update: args.update,
                // Do not overwrite user's config.json during /UPDATE or silent CI installs.
                apply_startup_pref: false,
            };
            ops::perform_install(&self_exe, &trailer, &opts, |_| {})?;
            return Ok(());
        }

        return ui::run(UiLaunchMode::Install {
            self_exe,
            trailer,
            initial_dir: install_dir,
            preview_only: false,
        });
    }

    // Bare stub (no payload attached): Uninstaller mode.
    let install_dir: PathBuf = if let Some(staged) = args.uninstall_stage_dir {
        staged
    } else {
        // Running directly from `<install_dir>\Uninstall Decibell.exe`: relocate to `%TEMP%`
        // so we can cleanly remove `<install_dir>\Uninstall Decibell.exe` and `<install_dir>`.
        let source_dir = self_exe
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(ops::default_install_dir);
        ops::relocate_uninstaller_to_temp(&self_exe, &source_dir, args.silent, args.purge)?;
        return Ok(());
    };

    let result = if args.silent {
        if !ops::wait_for_exit(&install_dir, Duration::from_secs(15)) {
            anyhow::bail!("Decibell is still running in {}", install_dir.display());
        }
        ops::perform_uninstall(&install_dir, args.purge, |_| {})
    } else {
        let version = ops::installed_version()
            .unwrap_or_else(|| decibell_installer::BUILD_VERSION.into());
        ui::run(UiLaunchMode::Uninstall {
            install_dir,
            version,
            preview_only: false,
        })
    };

    ops::schedule_temp_self_delete(&self_exe);
    result
}
