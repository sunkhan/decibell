//! What this install is: the executable's directory, its `resources/` (the files a release bakes
//! in: `install.json`, `gifs.json`; Electron's `process.resourcesPath`), and the
//! package kind the packaging step stamped into `resources/install.json`.
//!
//! "Packaged" is Electron's `app.isPackaged`: a ship build (feature `ship`) running from a package,
//! i.e. with an install stamp. A development build, or a ship binary run straight from `target/`,
//! is not packaged: no updater.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;

/// The package formats the release workflow builds (`gpui-client/packaging/`), as stamped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `Decibell-<v>-x86_64.AppImage`: updates itself (Electron's Linux self-update format).
    AppImage,
    /// `decibell-<v>-linux-x86_64.tar.gz`, unpacked anywhere.
    Tarball,
    /// The `.deb`: dpkg / apt own the files.
    Deb,
    /// The AUR package (built from the tarball by makepkg): pacman owns the files.
    Aur,
    /// The Windows installer (NSIS, per user): updates itself by running the next installer.
    Nsis,
    /// The macOS Apple Silicon `.app` bundle (`Decibell.app`): updates itself by swapping the
    /// bundle atomically on restart with a trial start and rollback.
    MacApp,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "appimage" => Kind::AppImage,
            "tarball" => Kind::Tarball,
            "deb" => Kind::Deb,
            "aur" => Kind::Aur,
            "nsis" => Kind::Nsis,
            "macos-app" => Kind::MacApp,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::AppImage => "appimage",
            Kind::Tarball => "tarball",
            Kind::Deb => "deb",
            Kind::Aur => "aur",
            Kind::Nsis => "nsis",
            Kind::MacApp => "macos-app",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Install {
    /// The directory the running executable is in (symlinks resolved).
    pub dir: PathBuf,
    /// `<dir>/resources`, or `<bundle>.app/Contents/Resources` inside a macOS `.app` bundle.
    pub resources: PathBuf,
    /// The enclosing `.app` bundle root when running from `<Name>.app/Contents/MacOS`.
    pub bundle: Option<PathBuf>,
    /// The stamp's kind; `None` outside a package.
    pub kind: Option<Kind>,
}

#[derive(Deserialize)]
struct Stamp {
    kind: String,
    #[serde(default)]
    version: String,
}

/// The running install (read once).
pub fn current() -> &'static Install {
    static INSTALL: OnceLock<Install> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let exe = std::env::current_exe().ok();
        let exe = exe.map(|e| strip_verbatim_prefix(e.canonicalize().unwrap_or(e)));
        let dir = exe.as_deref().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
        read(&dir)
    })
}

/// Strips Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\host\share` ->
/// `\\host\share`) returned by `Path::canonicalize()`. Windows Control Panel (`appwiz.cpl`) and
/// other Win32 shell APIs reject `\\?\` paths in `UninstallString` with an access error.
pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    let cleaned = strip_windows_verbatim_str(s);
    if cleaned.len() == s.len() { path } else { PathBuf::from(cleaned) }
}

fn strip_windows_verbatim_str(s: &str) -> String {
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

/// If `exe_dir` is `…/<Name>.app/Contents/MacOS`, returns `Some(…/<Name>.app)`.
pub fn macos_app_bundle_root(exe_dir: &Path) -> Option<PathBuf> {
    if exe_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = exe_dir.parent()?;
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    if bundle.extension()?.to_str()? != "app" {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// The install whose executable lives in `dir`.
pub fn read(dir: &Path) -> Install {
    let bundle = macos_app_bundle_root(dir);
    let resources = match &bundle {
        Some(bundle) => bundle.join("Contents").join("Resources"),
        None => dir.join("resources"),
    };
    let kind = std::fs::read(resources.join("install.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Stamp>(strip_bom(&bytes)).ok())
        .and_then(|stamp| {
            if !stamp.version.is_empty() && stamp.version != crate::VERSION {
                // A binary from one release beside another release's resources: trust neither.
                log::warn!("[install] the stamp says {} but this is {}", stamp.version, crate::VERSION);
                return None;
            }
            Kind::parse(&stamp.kind)
        });
    #[cfg(feature = "test-hooks")]
    let kind = match std::env::var("DECIBELL_TEST_INSTALL_KIND") {
        Ok(value) => Kind::parse(&value),
        Err(_) => kind,
    };
    Install { dir: dir.to_path_buf(), resources, bundle, kind }
}

/// Electron's `app.isPackaged`: a shipped build running from a package. Development builds are
/// packaged only when a self-test says so (`test-hooks`: `DECIBELL_TEST_INSTALL_KIND`).
pub fn packaged() -> bool {
    let install = current();
    (cfg!(feature = "ship") || cfg!(feature = "test-hooks")) && install.kind.is_some()
}

/// A file of `resources/` with a UTF-8 BOM taken off (a hand-written file on Windows: PowerShell's
/// `Out-File -Encoding utf8` writes one).
pub fn resource(name: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(current().resources.join(name)).ok()?;
    Some(strip_bom(&bytes).to_vec())
}

pub fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// The operating system as Electron's `process.platform` names it.
pub fn platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()).kind, None);
        std::fs::create_dir(dir.path().join("resources")).unwrap();
        let stamp = dir.path().join("resources/install.json");
        std::fs::write(&stamp, format!("\u{feff}{{\"kind\":\"appimage\",\"version\":\"{}\"}}", crate::VERSION)).unwrap();
        assert_eq!(read(dir.path()).kind, Some(Kind::AppImage));
        std::fs::write(&stamp, r#"{"kind":"nsis","version":"0.0.0-other"}"#).unwrap();
        assert_eq!(read(dir.path()).kind, None, "another release's stamp");
        std::fs::write(&stamp, r#"{"kind":"zip"}"#).unwrap();
        assert_eq!(read(dir.path()).kind, None);
    }

    #[test]
    fn reads_macos_app_bundle_layout() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Decibell.app");
        let macos_dir = app.join("Contents/MacOS");
        let resources_dir = app.join("Contents/Resources");
        std::fs::create_dir_all(&macos_dir).unwrap();
        std::fs::create_dir_all(&resources_dir).unwrap();
        std::fs::write(
            resources_dir.join("install.json"),
            format!(r#"{{"kind":"macos-app","version":"{}"}}"#, crate::VERSION),
        )
        .unwrap();

        let install = read(&macos_dir);
        assert_eq!(install.bundle.as_deref(), Some(app.as_path()));
        assert_eq!(install.resources, resources_dir);
        assert_eq!(install.kind, Some(Kind::MacApp));
        assert_eq!(Kind::MacApp.as_str(), "macos-app");
        assert_eq!(macos_app_bundle_root(dir.path()), None);
    }

    #[test]
    fn names_the_platform_as_electron() {
        assert!(["linux", "win32", "darwin"].contains(&platform()) || !platform().is_empty());
    }

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\Alice\AppData\Local\Programs\Decibell Native"),
            r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\Decibell Native"),
            r"\\server\share\Decibell Native"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"),
            r"C:\Users\Alice\AppData\Local\Programs\Decibell Native"
        );
        assert_eq!(strip_windows_verbatim_str("/opt/decibell"), "/opt/decibell");
    }
}
