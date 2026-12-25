//! Batch manifest scanning, strict path sanitization, unique destination
//! allocation, and prefix SHA-256 hashing for Direct P2P file transfers.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use ring::digest::{Context as Sha256Context, SHA256};
use serde::{Deserialize, Serialize};

/// Maximum files allowed in one P2P batch to guard receiver memory / inode exhaustion.
pub const MAX_BATCH_ITEMS: usize = 100_000;
/// Maximum serialized manifest JSON size (16 MiB).
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
/// Maximum preview items sent in OFFER over central.
pub const MAX_OFFER_PREVIEW_ITEMS: usize = 8;

/// One entry inside an encrypted P2P batch manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestItem {
    pub index: u32,
    /// Strictly sanitized POSIX-style relative path (e.g. `"video.mp4"` or `"modpack/mods/a.jar"`).
    pub rel_path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub is_dir: bool,
}

/// Complete manifest sent encrypted inside the P2P tunnel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchManifest {
    pub display_name: String,
    pub is_folder: bool,
    pub file_count: u32,
    pub total_bytes: u64,
    pub items: Vec<ManifestItem>,
}

/// Local sender-side batch: the wire manifest plus the local filesystem path for each item.
#[derive(Clone, Debug)]
pub struct LocalBatch {
    pub manifest: BatchManifest,
    /// Parallel to `manifest.items` (indexed by `item.index`).
    pub source_paths: Vec<PathBuf>,
}

/// Windows reserved device basenames (case-insensitive, with or without extension).
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Sanitize a single filename or path segment for safe writing on Linux, Windows, and macOS.
pub fn sanitize_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_end_matches(['.', ' ']).to_string();
    let mut name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "file".to_string()
    } else {
        trimmed
    };
    // Cap segment byte length to 200 bytes cleanly on char boundaries.
    if name.len() > 200 {
        let mut end = 200;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
        name = name.trim_end_matches(['.', ' ']).to_string();
        if name.is_empty() {
            name = "file".to_string();
        }
    }
    let stem_upper = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&stem_upper.as_str()) {
        name = format!("_{name}");
    }
    name
}

/// Validate and normalize an untrusted relative path received from a remote peer.
/// Rejects empty paths, absolute paths, `..`, `.`, drive prefixes, NUL/control characters,
/// or backslashes masquerading as traversal, and returns a clean relative `PathBuf` + POSIX string.
pub fn sanitize_remote_rel_path(raw: &str) -> Result<(String, PathBuf), String> {
    if raw.is_empty() || raw.len() > 1024 {
        return Err("invalid relative path length".into());
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\0') {
        return Err("absolute or NUL path rejected".into());
    }
    let mut clean_parts = Vec::new();
    for part in raw.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("unsafe path component in '{raw}'"));
        }
        // Reject Windows drive-letter prefixes like "C:"
        if part.len() >= 2 && part.as_bytes()[1] == b':' {
            return Err(format!("drive prefix rejected in '{raw}'"));
        }
        let seg = sanitize_segment(part);
        clean_parts.push(seg);
    }
    if clean_parts.is_empty() || clean_parts.len() > 64 {
        return Err("path depth out of bounds".into());
    }
    let mut pb = PathBuf::new();
    for p in &clean_parts {
        pb.push(p);
    }
    // Paranoia check using std::path::Path components.
    for comp in pb.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err("non-normal path component".into());
        }
    }
    Ok((clean_parts.join("/"), pb))
}

/// Scan one or more local file/folder paths into a `LocalBatch`.
/// Symlinks are skipped so a malicious or accidental symlink loop cannot pull
/// unintended files outside the selected tree.
pub fn scan_local_paths(paths: &[PathBuf]) -> Result<LocalBatch, String> {
    if paths.is_empty() {
        return Err("No files selected".into());
    }

    let mut items: Vec<ManifestItem> = Vec::new();
    let mut source_paths: Vec<PathBuf> = Vec::new();
    let mut seen_rel: HashSet<String> = HashSet::new();
    let mut file_count: u32 = 0;
    let mut total_bytes: u64 = 0;

    let single_input = paths.len() == 1;
    let first_meta = fs::symlink_metadata(&paths[0])
        .map_err(|e| format!("Cannot read '{}': {e}", paths[0].display()))?;
    let is_folder = !single_input || first_meta.is_dir();

    let display_name = if single_input {
        paths[0]
            .file_name()
            .and_then(|n| n.to_str())
            .map(sanitize_segment)
            .unwrap_or_else(|| "transfer".into())
    } else {
        let first_name = paths[0]
            .file_name()
            .and_then(|n| n.to_str())
            .map(sanitize_segment)
            .unwrap_or_else(|| "files".into());
        format!("{first_name} (+{} more)", paths.len() - 1)
    };

    for input in paths {
        let meta = fs::symlink_metadata(input)
            .map_err(|e| format!("Cannot read '{}': {e}", input.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let base_name = input
            .file_name()
            .and_then(|n| n.to_str())
            .map(sanitize_segment)
            .unwrap_or_else(|| "file".into());

        if meta.is_file() {
            let rel = unique_rel(&base_name, &mut seen_rel);
            let size = meta.len();
            let idx = u32::try_from(items.len()).map_err(|_| "Too many files".to_string())?;
            items.push(ManifestItem { index: idx, rel_path: rel, size_bytes: size, is_dir: false });
            source_paths.push(input.clone());
            file_count = file_count.saturating_add(1);
            total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "Total batch size overflows u64".to_string())?;
        } else if meta.is_dir() {
            // If sending a single folder, paths inside are relative to that folder's root
            // (receiver places them inside a folder named `display_name`).
            // If sending multiple inputs including folders, prefix with the folder name.
            let prefix = if single_input { String::new() } else { base_name };
            walk_dir(
                input,
                &prefix,
                &mut items,
                &mut source_paths,
                &mut seen_rel,
                &mut file_count,
                &mut total_bytes,
                0,
            )?;
        }
    }

    if file_count == 0 {
        return Err("Selected folder contains no files".into());
    }

    Ok(LocalBatch {
        manifest: BatchManifest {
            display_name,
            is_folder,
            file_count,
            total_bytes,
            items,
        },
        source_paths,
    })
}

fn unique_rel(candidate: &str, seen_lower: &mut HashSet<String>) -> String {
    if seen_lower.insert(candidate.to_ascii_lowercase()) {
        return candidate.to_string();
    }
    let path = Path::new(candidate);
    let parent = path.parent().and_then(|p| p.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 1..100_000u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let full = if parent.is_empty() { name } else { format!("{parent}/{name}") };
        if seen_lower.insert(full.to_ascii_lowercase()) {
            return full;
        }
    }
    format!("{candidate}_dup")
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    dir: &Path,
    rel_prefix: &str,
    items: &mut Vec<ManifestItem>,
    source_paths: &mut Vec<PathBuf>,
    seen_rel: &mut HashSet<String>,
    file_count: &mut u32,
    total_bytes: &mut u64,
    depth: usize,
) -> Result<(), String> {
    if depth > 48 {
        return Err("Folder nesting exceeds maximum depth (48)".into());
    }
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .map_err(|e| format!("Cannot read directory '{}': {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    let mut had_child = false;
    for entry in entries {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let seg = entry
            .file_name()
            .to_str()
            .map(sanitize_segment)
            .unwrap_or_else(|| "item".into());
        let rel = if rel_prefix.is_empty() {
            seg
        } else {
            format!("{rel_prefix}/{seg}")
        };
        if meta.is_file() {
            if items.len() >= MAX_BATCH_ITEMS {
                return Err(format!("Batch exceeds maximum of {MAX_BATCH_ITEMS} items"));
            }
            let rel = unique_rel(&rel, seen_rel);
            let size = meta.len();
            let idx = u32::try_from(items.len()).map_err(|_| "Too many items".to_string())?;
            items.push(ManifestItem { index: idx, rel_path: rel, size_bytes: size, is_dir: false });
            source_paths.push(path);
            *file_count = file_count.saturating_add(1);
            *total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| "Total batch size overflows u64".to_string())?;
            had_child = true;
        } else if meta.is_dir() {
            had_child = true;
            walk_dir(&path, &rel, items, source_paths, seen_rel, file_count, total_bytes, depth + 1)?;
        }
    }
    if !had_child && !rel_prefix.is_empty() && items.len() < MAX_BATCH_ITEMS {
        let rel = unique_rel(rel_prefix, seen_rel);
        let idx = u32::try_from(items.len()).map_err(|_| "Too many items".to_string())?;
        items.push(ManifestItem { index: idx, rel_path: rel, size_bytes: 0, is_dir: true });
        source_paths.push(dir.to_path_buf());
    }
    Ok(())
}

/// Validate a remote manifest received over the E2EE tunnel against the
/// summary the user originally approved in the `OFFER`.
pub fn validate_remote_manifest(
    manifest: &BatchManifest,
    expected_file_count: u32,
    expected_total_bytes: u64,
) -> Result<Vec<PathBuf>, String> {
    if manifest.items.is_empty() || manifest.items.len() > MAX_BATCH_ITEMS {
        return Err("Manifest item count out of bounds".into());
    }
    if !manifest.is_folder && (manifest.items.len() != 1 || manifest.items[0].is_dir) {
        return Err("Single-file manifest must contain exactly one file".into());
    }
    let max_dirs = (expected_file_count as usize).saturating_add(4096);
    let mut actual_files: u32 = 0;
    let mut actual_dirs: usize = 0;
    let mut actual_bytes: u64 = 0;
    let mut seen_lower = HashSet::with_capacity(manifest.items.len());
    let mut dir_paths = HashSet::new();
    let mut file_paths = HashSet::with_capacity(manifest.items.len());
    let mut rel_paths = Vec::with_capacity(manifest.items.len());

    for (i, item) in manifest.items.iter().enumerate() {
        if item.index as usize != i {
            return Err("Manifest indices out of order".into());
        }
        let (norm, pb) = sanitize_remote_rel_path(&item.rel_path)?;
        let lower = norm.to_ascii_lowercase();
        if !seen_lower.insert(lower.clone()) {
            return Err("Duplicate relative path in manifest".into());
        }
        // Reject file/directory prefix conflicts (e.g. file "a" and "a/b") and
        // directory names colliding with a file's `.part` sidecar (e.g. file "a" and dir "a.part").
        let mut cursor = lower.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if file_paths.contains(parent) {
                return Err("Manifest path conflicts with file ancestor".into());
            }
            if let Some(stem) = parent.strip_suffix(".part") {
                if file_paths.contains(stem) {
                    return Err("Manifest directory collides with .part sidecar".into());
                }
            }
            dir_paths.insert(parent.to_string());
            cursor = parent;
        }
        if item.is_dir {
            actual_dirs += 1;
            if actual_dirs > max_dirs {
                return Err("Manifest directory count exceeds limit".into());
            }
            if file_paths.contains(&lower) {
                return Err("Manifest directory conflicts with file path".into());
            }
            if let Some(stem) = lower.strip_suffix(".part") {
                if file_paths.contains(stem) {
                    return Err("Manifest directory collides with .part sidecar".into());
                }
            }
            dir_paths.insert(lower);
        } else {
            if dir_paths.contains(&lower) {
                return Err("Manifest file conflicts with directory path".into());
            }
            // Reject `.part` sidecar collisions within the same batch ("x" and "x.part",
            // as well as chained "a.part" and "a.part.part" against files or directories).
            if let Some(stem) = lower.strip_suffix(".part") {
                if file_paths.contains(stem) {
                    return Err("Manifest file collides with .part sidecar".into());
                }
            }
            let part_name = format!("{lower}.part");
            if file_paths.contains(&part_name) || dir_paths.contains(&part_name) {
                return Err("Manifest file collides with .part sidecar".into());
            }
            file_paths.insert(lower);
            actual_files = actual_files.saturating_add(1);
            actual_bytes = actual_bytes
                .checked_add(item.size_bytes)
                .ok_or_else(|| "Manifest byte sum overflow".to_string())?;
        }
        rel_paths.push(pb);
    }

    if actual_files != expected_file_count || manifest.file_count != expected_file_count {
        return Err(format!(
            "Manifest file count mismatch (offered {expected_file_count}, got {actual_files}, header {})",
            manifest.file_count
        ));
    }
    if actual_bytes != expected_total_bytes || manifest.total_bytes != expected_total_bytes {
        return Err(format!(
            "Manifest total size mismatch (offered {expected_total_bytes}, got {actual_bytes}, header {})",
            manifest.total_bytes
        ));
    }
    Ok(rel_paths)
}

/// Lexically normalize a filesystem path for case-insensitive collision comparisons
/// (strips Windows `\\?\` / `\\?\UNC\` verbatim prefixes, canonicalizes separators,
/// resolves `.` and `..`, and lowercases path components).
pub fn normalize_path_key(path: &Path) -> PathBuf {
    use std::path::Component;
    let raw = path.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let mut parts: Vec<String> = Vec::new();
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    for comp in Path::new(&stripped).components() {
        match comp {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_string_lossy().to_ascii_lowercase());
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_ascii_lowercase());
            }
        }
    }
    let mut out = PathBuf::new();
    if let Some(p) = prefix {
        if has_root {
            out.push(format!("{p}{}", std::path::MAIN_SEPARATOR));
        } else {
            out.push(p);
        }
    } else if has_root {
        out.push(std::path::MAIN_SEPARATOR_STR);
    }
    for seg in parts {
        out.push(seg);
    }
    out
}

/// True when `candidate` (or its `.part` sidecar) collides with or overlaps as an
/// ancestor/descendant of any normalized active/resumable transfer destination in `reserved`.
pub fn conflicts_with_reserved(candidate: &Path, reserved: &[PathBuf]) -> bool {
    let nc = normalize_path_key(candidate);
    let nc_part = normalize_path_key(&with_part(candidate));
    for nr in reserved {
        let nr_part = with_part(nr);
        if nc == *nr
            || nc == nr_part
            || nc_part == *nr
            || nc_part == nr_part
            || nc.starts_with(nr)
            || nc_part.starts_with(nr)
            || nr.starts_with(&nc)
            || nr_part.starts_with(&nc)
        {
            return true;
        }
    }
    false
}

/// True when a parent destination directory `dest_dir` is equal to or nested inside any
/// normalized active/resumable transfer destination (or its `.part` path) in `reserved`.
/// Allows normal sibling downloads into a shared parent folder like `Downloads`.
pub fn dest_dir_inside_reserved(dest_dir: &Path, reserved: &[PathBuf]) -> bool {
    let nd = normalize_path_key(dest_dir);
    if nd.as_os_str().is_empty() {
        return false;
    }
    for nr in reserved {
        if nr.as_os_str().is_empty() {
            continue;
        }
        if nd == *nr || nd.starts_with(nr) || nd.starts_with(with_part(nr)) {
            return true;
        }
    }
    false
}

/// Reserve a non-colliding path inside `dir` for a file or folder named `raw_name`.
pub fn unique_dest_path(dir: &Path, raw_name: &str, is_folder: bool) -> PathBuf {
    unique_dest_path_avoiding(dir, raw_name, is_folder, &[])
}

/// Reserve a non-colliding path inside `dir` that neither exists on disk nor conflicts
/// with any normalized active/resumable transfer destination in `reserved`.
pub fn unique_dest_path_avoiding(
    dir: &Path,
    raw_name: &str,
    is_folder: bool,
    reserved: &[PathBuf],
) -> PathBuf {
    let is_taken = |p: &Path| {
        p.exists() || with_part(p).exists() || conflicts_with_reserved(p, reserved)
    };
    let clean = sanitize_segment(raw_name);
    let candidate = dir.join(&clean);
    if !is_taken(&candidate) {
        return candidate;
    }
    let (stem, ext) = if is_folder {
        (clean.as_str(), None)
    } else {
        match clean.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
            _ => (clean.as_str(), None),
        }
    };
    for n in 1..100_000u32 {
        let name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let p = dir.join(&name);
        if !is_taken(&p) {
            return p;
        }
    }
    dir.join(format!("{clean}_p2p"))
}

/// Temporary `.part` path alongside a target file path.
pub fn with_part(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Compute the SHA-256 of the first `len` bytes of `path` using `ring` (hardware SHA-NI)
/// and return both the prefix digest and the live `Sha256Context` primed at offset `len`
/// so callers can continue hashing the remainder of the file in a single pass.
///
/// Calls `on_tick` periodically (~every 4 MiB) so callers can check cancellation flags and
/// emit UDP keepalives while hashing multi-GB resumed prefixes.
pub fn hash_file_prefix_with_context(
    path: &Path,
    len: u64,
    mut on_tick: impl FnMut() -> Result<(), String>,
) -> Result<([u8; 32], Sha256Context), String> {
    let mut f = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let mut ctx = Sha256Context::new(&SHA256);
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = len;
    let mut since_tick: usize = 0;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = f
            .read(&mut buf[..want])
            .map_err(|e| format!("read prefix '{}': {e}", path.display()))?;
        if n == 0 {
            return Err("file shorter than requested prefix length".into());
        }
        ctx.update(&buf[..n]);
        remaining -= n as u64;
        since_tick += n;
        if since_tick >= 4 * 1024 * 1024 {
            since_tick = 0;
            on_tick()?;
        }
    }
    let digest = ctx.clone().finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Ok((out, ctx))
}

/// Compute the SHA-256 of the first `len` bytes of `path`.
pub fn hash_file_prefix(path: &Path, len: u64) -> io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut ctx = Sha256Context::new(&SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file shorter than requested prefix length",
            ));
        }
        ctx.update(&buf[..n]);
        remaining -= n as u64;
    }
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_dests_catch_slash_variants_and_parent_child_overlaps() {
        let reserved = vec![
            normalize_path_key(Path::new(r"C:/Users/Alice/Downloads/Album")),
            normalize_path_key(Path::new(r"C:/Users/Alice/Downloads/archive")),
        ];
        // Slash/case variant exact collision
        assert!(conflicts_with_reserved(
            Path::new(r"C:\users\alice\downloads\album"),
            &reserved
        ));
        // Single file saved inside an active folder
        assert!(conflicts_with_reserved(
            Path::new(r"C:\Users\Alice\Downloads\Album\track1.flac"),
            &reserved
        ));
        // Folder wrapping an active destination
        assert!(conflicts_with_reserved(
            Path::new(r"C:\Users\Alice\Downloads"),
            &reserved
        ));
        // Nested folder passing through an active single file target
        assert!(conflicts_with_reserved(
            Path::new(r"C:\Users\Alice\Downloads\archive\sub"),
            &reserved
        ));
        // Sibling with shared string prefix must NOT collide
        assert!(!conflicts_with_reserved(
            Path::new(r"C:\Users\Alice\Downloads\Album2"),
            &reserved
        ));
        assert!(!conflicts_with_reserved(
            Path::new(r"C:\Users\Alice\Downloads\archive_2.zip"),
            &reserved
        ));
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        assert!(sanitize_remote_rel_path("../secret.txt").is_err());
        assert!(sanitize_remote_rel_path("a/../../b").is_err());
        assert!(sanitize_remote_rel_path("/etc/passwd").is_err());
        assert!(sanitize_remote_rel_path("\\Windows\\System32").is_err());
        assert!(sanitize_remote_rel_path("C:/Users/x").is_err());
        assert!(sanitize_remote_rel_path("a/./b").is_err());
        assert!(sanitize_remote_rel_path("").is_err());
        let (norm, pb) = sanitize_remote_rel_path("modpack/mods/cool.jar").unwrap();
        assert_eq!(norm, "modpack/mods/cool.jar");
        assert_eq!(pb, PathBuf::from("modpack").join("mods").join("cool.jar"));
    }

    #[test]
    fn sanitizes_windows_reserved_names() {
        assert_eq!(sanitize_segment("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_segment("CON .txt"), "_CON .txt");
        assert_eq!(sanitize_segment("NUL   .bin"), "_NUL   .bin");
        assert_eq!(sanitize_segment("nul"), "_nul");
        assert_eq!(sanitize_segment("file:name?.mp4"), "file_name_.mp4");
    }

    #[test]
    fn rejects_manifest_collisions_and_dir_bombs() {
        let mk_item = |index: u32, rel_path: &str, size_bytes: u64, is_dir: bool| ManifestItem {
            index,
            rel_path: rel_path.to_string(),
            size_bytes,
            is_dir,
        };
        // Case-insensitive duplicate rejected.
        let dup = BatchManifest {
            display_name: "f".into(),
            is_folder: true,
            file_count: 2,
            total_bytes: 10,
            items: vec![
                mk_item(0, "Report.pdf", 5, false),
                mk_item(1, "report.pdf", 5, false),
            ],
        };
        assert!(validate_remote_manifest(&dup, 2, 10).is_err());

        // File/directory prefix conflict rejected.
        let prefix = BatchManifest {
            display_name: "f".into(),
            is_folder: true,
            file_count: 2,
            total_bytes: 10,
            items: vec![
                mk_item(0, "a", 5, false),
                mk_item(1, "a/b.txt", 5, false),
            ],
        };
        assert!(validate_remote_manifest(&prefix, 2, 10).is_err());

        // `.part` sidecar collision rejected.
        let part_clash = BatchManifest {
            display_name: "f".into(),
            is_folder: true,
            file_count: 2,
            total_bytes: 10,
            items: vec![
                mk_item(0, "movie.mp4", 5, false),
                mk_item(1, "movie.mp4.part", 5, false),
            ],
        };
        assert!(validate_remote_manifest(&part_clash, 2, 10).is_err());

        // Directory bomb rejected.
        let mut items = vec![mk_item(0, "a.txt", 1, false)];
        for i in 1..=5000u32 {
            items.push(mk_item(i, &format!("d{i}"), 0, true));
        }
        let bomb = BatchManifest {
            display_name: "f".into(),
            is_folder: true,
            file_count: 1,
            total_bytes: 1,
            items,
        };
        assert!(validate_remote_manifest(&bomb, 1, 1).is_err());
    }

    #[test]
    fn scans_folder_and_validates_manifest() {
        let tmp = std::env::temp_dir().join(format!("decibell_p2p_manifest_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("a.txt"), b"hello").unwrap();
        fs::write(tmp.join("sub").join("b.bin"), b"0123456789").unwrap();

        let batch = scan_local_paths(std::slice::from_ref(&tmp)).unwrap();
        assert!(batch.manifest.is_folder);
        assert_eq!(batch.manifest.file_count, 2);
        assert_eq!(batch.manifest.total_bytes, 15);
        assert_eq!(batch.manifest.items.len(), 2);

        let paths = validate_remote_manifest(&batch.manifest, 2, 15).unwrap();
        assert_eq!(paths.len(), 2);
        // Bait-and-switch size mismatch rejected.
        assert!(validate_remote_manifest(&batch.manifest, 2, 14).is_err());
        assert!(validate_remote_manifest(&batch.manifest, 1, 15).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }
}
