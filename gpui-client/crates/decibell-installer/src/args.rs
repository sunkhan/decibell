//! NSIS-compatible command-line parser for `decibell-setup.exe` and `Uninstall Decibell.exe`.
//!
//! Supported switches (matching `decibell-release::apply` and `test-install.ps1`):
//! - `/S` — silent (headless, no GUI)
//! - `/UPDATE` — silent in-place update (stages existing files into `previous\` for rollback)
//! - `/D=<path>` — install directory (MUST be last when unquoted with spaces, per NSIS rules)
//! - `/PURGE` — when running silent uninstall, also delete `%APPDATA%\decibell` & `%LOCALAPPDATA%\Decibell`
//! - `/UNINSTALL-STAGE=<dir>` — internal switch used after self-relocating to `%TEMP%`
//! - `--preview-installer` / `--preview-uninstaller` — opens the UI in interactive preview mode

use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SetupArgs {
    pub silent: bool,
    pub update: bool,
    pub purge: bool,
    pub install_dir: Option<PathBuf>,
    pub uninstall_stage_dir: Option<PathBuf>,
    pub preview_mode: Option<PreviewMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMode {
    Installer,
    Uninstaller,
}

/// Parses a raw Windows command line string (including `argv[0]`).
///
/// Handles NSIS's special rule where `/D=...` at the end of the command line takes the entire
/// remainder of the line verbatim (even if unquoted and containing spaces).
pub fn parse_windows_cmdline(cmdline: &str) -> SetupArgs {
    let mut args = SetupArgs::default();
    let rest = skip_first_token(cmdline);
    let mut s = rest.trim_start();

    while !s.is_empty() {
        // NSIS rule: `/D=` consumes the rest of the command line (unquoted spaces allowed).
        if s.len() >= 3
            && (s.as_bytes()[0] == b'/' || s.as_bytes()[0] == b'-')
            && s.as_bytes()[1].eq_ignore_ascii_case(&b'd')
            && s.as_bytes()[2] == b'='
        {
            let dir = strip_outer_quotes(s[3..].trim());
            if !dir.is_empty() {
                args.install_dir = Some(strip_verbatim_prefix(Path::new(dir)));
            }
            break;
        }

        let (token, next) = take_token(s);
        s = next.trim_start();
        apply_token(&mut args, &token);
    }

    if args.update {
        args.silent = true;
    }
    args
}

/// Fallback parser from `std::env::args_os()` (for tests or non-Windows invocation).
pub fn parse_args_iter<I, S>(iter: I) -> SetupArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = SetupArgs::default();
    for raw in iter.into_iter().skip(1) {
        let tok = raw.as_ref();
        if tok.len() >= 3
            && (tok.as_bytes()[0] == b'/' || tok.as_bytes()[0] == b'-')
            && tok.as_bytes()[1].eq_ignore_ascii_case(&b'd')
            && tok.as_bytes()[2] == b'='
        {
            let dir = strip_outer_quotes(tok[3..].trim());
            if !dir.is_empty() {
                args.install_dir = Some(strip_verbatim_prefix(Path::new(dir)));
            }
            continue;
        }
        apply_token(&mut args, tok);
    }
    if args.update {
        args.silent = true;
    }
    args
}

fn apply_token(args: &mut SetupArgs, token: &str) {
    let upper = token.to_ascii_uppercase();
    if upper == "/S" || upper == "--SILENT" {
        args.silent = true;
    } else if upper == "/UPDATE" || upper == "--UPDATE" {
        args.update = true;
        args.silent = true;
    } else if upper == "/PURGE" || upper == "--PURGE" {
        args.purge = true;
    } else if upper == "--PREVIEW-INSTALLER" {
        args.preview_mode = Some(PreviewMode::Installer);
    } else if upper == "--PREVIEW-UNINSTALLER" {
        args.preview_mode = Some(PreviewMode::Uninstaller);
    } else if let Some(val) = strip_prefix_ignore_ascii_case(token, "/UNINSTALL-STAGE=") {
        let dir = strip_outer_quotes(val.trim());
        if !dir.is_empty() {
            args.uninstall_stage_dir = Some(strip_verbatim_prefix(Path::new(dir)));
        }
    }
}

/// Strips Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\host\share` ->
/// `\\host\share`). Older auto-updaters passed `Path::canonicalize()` results via `/D=\\?\...`,
/// which breaks Windows Control Panel (`appwiz.cpl`) when written into `UninstallString`.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    PathBuf::from(strip_windows_verbatim_str(s))
}

pub fn strip_windows_verbatim_str(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return format!(r"\\{}", &rest[4..]);
        }
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return rest.to_string();
        }
    }
    s.to_string()
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_outer_quotes(s: &str) -> &str {
    s.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(s)
}

fn skip_first_token(s: &str) -> &str {
    let s = s.trim_start();
    if let Some(after_quote) = s.strip_prefix('"') {
        if let Some(end) = after_quote.find('"') {
            return &after_quote[end + 1..];
        }
        return "";
    }
    match s.find(char::is_whitespace) {
        Some(idx) => &s[idx..],
        None => "",
    }
}

fn take_token(s: &str) -> (String, &str) {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut iter = s.char_indices();
    while let Some((idx, ch)) = iter.next() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                return (out, &s[idx..]);
            }
            c => out.push(c),
        }
    }
    (out, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nsis_updater_invocation_with_unquoted_spaces() {
        let cmd = r#""C:\Users\Alice\AppData\Roaming\decibell\update\Decibell-0.9.1-x64-setup.exe" /S /UPDATE /D=C:\Users\Alice\AppData\Local\Programs\Decibell Native"#;
        let parsed = parse_windows_cmdline(cmd);
        assert!(parsed.silent);
        assert!(parsed.update);
        assert_eq!(
            parsed.install_dir,
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"))
        );
    }

    #[test]
    fn parses_silent_uninstall_with_stage_dir_and_purge() {
        let cmd = r#""C:\Temp\decibell-uninstall-123.exe" /S /PURGE "/UNINSTALL-STAGE=C:\Users\Alice\AppData\Local\Programs\Decibell Native""#;
        let parsed = parse_windows_cmdline(cmd);
        assert!(parsed.silent);
        assert!(parsed.purge);
        assert_eq!(
            parsed.uninstall_stage_dir,
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"))
        );
    }

    #[test]
    fn strips_verbatim_prefix_from_install_and_uninstall_stage_dirs() {
        let cmd = r#""C:\Users\Alice\AppData\Roaming\decibell\update\Decibell-0.9.4-x64-setup.exe" /S /UPDATE /D=\\?\C:\Users\Alice\AppData\Local\Programs\Decibell Native"#;
        let parsed = parse_windows_cmdline(cmd);
        assert_eq!(
            parsed.install_dir,
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"))
        );

        let unc = r#""setup.exe" /S /UPDATE /D=\\?\UNC\fileserver\apps\Decibell Native"#;
        assert_eq!(
            parse_windows_cmdline(unc).install_dir,
            Some(PathBuf::from(r"\\fileserver\apps\Decibell Native"))
        );

        let uninst = r#""C:\Temp\decibell-uninstall-1.exe" "/UNINSTALL-STAGE=\\?\C:\Users\Alice\AppData\Local\Programs\Decibell Native""#;
        assert_eq!(
            parse_windows_cmdline(uninst).uninstall_stage_dir,
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"))
        );
    }
}
