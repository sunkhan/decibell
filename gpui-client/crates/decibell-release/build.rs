//! Bakes what a release build fixes at build time:
//!
//! - `DECIBELL_VERSION`: the native client's version from `gpui-client/VERSION`
//!   (`MAJOR.MINOR.PATCH[-pre]`). About, the device list, and the updater all show it.
//! - `DECIBELL_UPDATE_PUBLIC_KEY` (optional, from the environment): the Ed25519 public key the
//!   update feed must be signed with, as base64 of the 32 raw bytes. Baked in, the updater refuses
//!   any feed whose signature doesn't verify; absent, it trusts HTTPS to GitHub and the SHA-512s
//!   in the feed, as electron-updater does (gpui-client/PACKAGING.md, "Updates").
//! - `DECIBELL_UPDATE_REPO` (default `sunkhan/decibell`), `DECIBELL_UPDATE_CHANNEL` (default
//!   `native-latest`), and `DECIBELL_UPDATE_BETA_CHANNEL` (default `native-beta`): where the
//!   stable and beta/RC feeds live, `https://github.com/<repo>/releases/download/<channel>/`.

use std::path::Path;

fn main() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let version_file = manifest.join("../../VERSION");
    println!("cargo::rerun-if-changed={}", version_file.display());
    println!("cargo::rerun-if-changed=build.rs");
    let text = std::fs::read_to_string(&version_file).unwrap_or_else(|e| {
        panic!("{}: {e} (gpui-client's version file)", version_file.display())
    });
    let version = parse_version(&text)
        .unwrap_or_else(|| panic!("{}: expected semver MAJOR.MINOR.PATCH[-pre], got {:?}", version_file.display(), text.trim()));
    println!("cargo::rustc-env=DECIBELL_VERSION={version}");
    // For dependents' build scripts (decibell-app's Windows resources).
    println!("cargo::metadata=VERSION={version}");

    for var in [
        "DECIBELL_UPDATE_PUBLIC_KEY",
        "DECIBELL_UPDATE_REPO",
        "DECIBELL_UPDATE_CHANNEL",
        "DECIBELL_UPDATE_BETA_CHANNEL",
    ] {
        println!("cargo::rerun-if-env-changed={var}");
    }
    let key = std::env::var("DECIBELL_UPDATE_PUBLIC_KEY").unwrap_or_default();
    let key = key.trim();
    if !key.is_empty() {
        // 32 bytes in base64 are 44 characters ending in one '='. A wrong value fails the build
        // rather than shipping an updater that refuses every feed.
        let ok = key.len() == 44
            && key.ends_with('=')
            && key[..43].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
        assert!(
            ok,
            "DECIBELL_UPDATE_PUBLIC_KEY must be base64 of a raw 32-byte Ed25519 public key \
             (gpui-client/PACKAGING.md, \"Signing key\")"
        );
    }
    println!("cargo::rustc-env=DECIBELL_UPDATE_PUBLIC_KEY_B64={key}");
    let repo = std::env::var("DECIBELL_UPDATE_REPO").unwrap_or_else(|_| "sunkhan/decibell".into());
    assert!(
        repo.split('/').count() == 2 && repo.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(&b)),
        "DECIBELL_UPDATE_REPO must be <owner>/<repo>"
    );
    println!("cargo::rustc-env=DECIBELL_UPDATE_REPO={repo}");
    let channel = std::env::var("DECIBELL_UPDATE_CHANNEL").unwrap_or_else(|_| "native-latest".into());
    assert!(
        !channel.is_empty() && channel.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "DECIBELL_UPDATE_CHANNEL must be a tag name"
    );
    println!("cargo::rustc-env=DECIBELL_UPDATE_CHANNEL={channel}");
    let beta_channel = std::env::var("DECIBELL_UPDATE_BETA_CHANNEL").unwrap_or_else(|_| "native-beta".into());
    assert!(
        !beta_channel.is_empty() && beta_channel.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "DECIBELL_UPDATE_BETA_CHANNEL must be a tag name"
    );
    println!("cargo::rustc-env=DECIBELL_UPDATE_BETA_CHANNEL={beta_channel}");
}

/// Parse `MAJOR.MINOR.PATCH[-pre][+meta]` from `gpui-client/VERSION`.
fn parse_version(raw: &str) -> Option<String> {
    let version = raw.trim();
    let core = version.split(['-', '+']).next()?;
    let parts: Vec<&str> = core.split('.').collect();
    let numeric = parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (*p == "0" || !p.starts_with('0')));
    let clean = version.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.+".contains(&b));
    (numeric && clean).then(|| version.to_string())
}
