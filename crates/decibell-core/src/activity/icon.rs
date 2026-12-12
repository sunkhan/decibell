//! Local game / application icon extraction for Activity Presence.
//!
//! - **Windows**: Extracts the 48×48 (or 32×32) icon embedded in the game's `.exe` via
//!   `PrivateExtractIconsW` + `GetIconInfo` + `GetDIBits`, preserving alpha transparency
//!   (including legacy masked icons) and encoding as a compact pure-Rust PNG (~9 KiB max).
//!   Falls back to Steam's local `appcache/librarycache` icon when available.
//! - **Linux**: Reads Steam's local `appcache/librarycache` icon for Steam/Proton games,
//!   or resolves a `.desktop` entry's `Icon=` PNG from standard XDG icon directories.
//!
//! Icons are capped at `MAX_ACTIVITY_ICON_BYTES` (24 KiB) and cached per game in
//! `GameDetector` so extraction runs at most once per game launch.

use std::path::{Path, PathBuf};

/// Hard cap on activity icon bytes (matches Central's validation limit).
pub const MAX_ACTIVITY_ICON_BYTES: usize = 24 * 1024;

/// Maximum icon edge length when encoding extracted RGBA icons (64×64 RGBA PNG ≈ 16.5 KiB).
const MAX_ENCODED_EDGE: u32 = 64;

/// Returns `true` when `bytes` is a non-empty PNG or JPEG within `MAX_ACTIVITY_ICON_BYTES`.
pub fn is_valid_icon_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_ACTIVITY_ICON_BYTES {
        return false;
    }
    let is_png = bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let is_jpeg = bytes.starts_with(&[0xFF, 0xD8, 0xFF]);
    is_png || is_jpeg
}

/// Extract a small PNG/JPEG icon for a detected game from its executable path, Steam cache,
/// or desktop entry. Returns `None` if no suitable icon is found.
pub fn extract_game_icon(
    exe_path: &str,
    exe_key: &str,
    steam_app_id: Option<u32>,
    steam_roots: &[PathBuf],
) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        if !exe_path.is_empty() {
            if let Some(png) = extract_windows_exe_icon(exe_path) {
                if is_valid_icon_bytes(&png) {
                    return Some(png);
                }
            }
        }
        if let Some(app_id) = steam_app_id {
            if let Some(bytes) = extract_steam_cached_icon(steam_roots, app_id) {
                return Some(bytes);
            }
        }
        let _ = exe_key;
        None
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(app_id) = steam_app_id {
            if let Some(bytes) = extract_steam_cached_icon(steam_roots, app_id) {
                return Some(bytes);
            }
        }
        if let Some(bytes) = extract_linux_desktop_icon(exe_path, exe_key) {
            return Some(bytes);
        }
        None
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (exe_path, exe_key, steam_app_id, steam_roots);
        None
    }
}

/// Look up Steam's locally cached square icon for `app_id` inside `<steam_root>/appcache/librarycache/`.
fn extract_steam_cached_icon(steam_roots: &[PathBuf], app_id: u32) -> Option<Vec<u8>> {
    for root in steam_roots {
        let cache = root.join("appcache").join("librarycache");
        // Legacy flat layout: `<appid>_icon.jpg` / `<appid>_icon.png`
        for ext in ["jpg", "png"] {
            let candidate = cache.join(format!("{app_id}_icon.{ext}"));
            if let Some(bytes) = read_valid_icon_file(&candidate) {
                return Some(bytes);
            }
        }
        // Modern per-app subdirectory layout: `<appid>/*_icon.jpg` or small square `.jpg`/`.png`
        let app_dir = cache.join(app_id.to_string());
        if let Ok(entries) = std::fs::read_dir(&app_dir) {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    name.contains("icon") && (name.ends_with(".jpg") || name.ends_with(".png"))
                })
                .collect();
            candidates.sort();
            for candidate in candidates {
                if let Some(bytes) = read_valid_icon_file(&candidate) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

fn read_valid_icon_file(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() as usize > MAX_ACTIVITY_ICON_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    is_valid_icon_bytes(&bytes).then_some(bytes)
}

// ── Windows `.exe` icon extraction ────────────────────────────────────────

#[cfg(target_os = "windows")]
fn extract_windows_exe_icon(exe_path: &str) -> Option<Vec<u8>> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GetIconInfo, PrivateExtractIconsW, HICON, ICONINFO,
    };

    let wide: Vec<u16> = OsStr::new(exe_path).encode_wide().collect();
    if wide.is_empty() || wide.len() >= 260 {
        return None;
    }
    let mut path_buf = [0u16; 260];
    path_buf[..wide.len()].copy_from_slice(&wide);

    let mut hicon = HICON::default();
    let mut icon_id: u32 = 0;
    let mut count = 0u32;
    for desired in [64i32, 48i32, 32i32] {
        count = unsafe {
            PrivateExtractIconsW(
                &path_buf,
                0,
                desired,
                desired,
                Some(std::slice::from_mut(&mut hicon)),
                Some(&mut icon_id),
                0,
            )
        };
        if count > 0 && !hicon.is_invalid() {
            break;
        }
    }
    if count == 0 || hicon.is_invalid() {
        return None;
    }

    struct IconGuard(HICON);
    impl Drop for IconGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
    let _icon_guard = IconGuard(hicon);

    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &mut info).ok()? };

    struct BitmapGuard(HBITMAP);
    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.0.0));
                }
            }
        }
    }
    let _color_guard = BitmapGuard(info.hbmColor);
    let _mask_guard = BitmapGuard(info.hbmMask);

    if info.hbmColor.is_invalid() {
        return None;
    }

    let mut bmp = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(info.hbmColor.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut BITMAP as *mut std::ffi::c_void),
        )
    };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }
    let w = bmp.bmWidth as u32;
    let h = bmp.bmHeight as u32;
    if w > 512 || h > 512 {
        return None;
    }

    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    struct DcGuard(windows::Win32::Graphics::Gdi::HDC);
    impl Drop for DcGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
    let _dc_guard = DcGuard(hdc);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            hdc,
            info.hbmColor,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut std::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return None;
    }

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let mut has_alpha = false;
    for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
        if src[3] != 0 {
            has_alpha = true;
        }
    }

    // Legacy 24-bit icons have alpha == 0 everywhere in `hbmColor` and store transparency in `hbmMask`.
    if !has_alpha {
        if !info.hbmMask.is_invalid() {
            let mut mask_bgra = vec![0u8; (w * h * 4) as usize];
            let mask_lines = unsafe {
                GetDIBits(
                    hdc,
                    info.hbmMask,
                    0,
                    h,
                    Some(mask_bgra.as_mut_ptr() as *mut std::ffi::c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if mask_lines > 0 {
                for (m, px) in mask_bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
                    // Mask pixel 0 (black) = opaque; 255 (white) = transparent.
                    px[3] = if m[0] == 0 { 255 } else { 0 };
                }
            } else {
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        } else {
            for px in rgba.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    }

    let (out_w, out_h, out_rgba) = if w > MAX_ENCODED_EDGE || h > MAX_ENCODED_EDGE {
        let scale = (MAX_ENCODED_EDGE as f32 / w.max(h) as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).clamp(1, MAX_ENCODED_EDGE);
        let nh = ((h as f32 * scale).round() as u32).clamp(1, MAX_ENCODED_EDGE);
        (nw, nh, downsample_rgba(&rgba, w, h, nw, nh))
    } else {
        (w, h, rgba)
    };

    Some(encode_rgba_png(out_w, out_h, &out_rgba))
}

// ── Linux `.desktop` icon lookup ──────────────────────────────────────────

#[cfg(target_os = "linux")]
fn extract_linux_desktop_icon(exe_path: &str, exe_key: &str) -> Option<Vec<u8>> {
    if exe_key.is_empty() {
        return None;
    }
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut desktop_dirs = Vec::new();
    if let Some(h) = &home {
        desktop_dirs.push(h.join(".local/share/applications"));
    }
    desktop_dirs.push(PathBuf::from("/usr/share/applications"));
    desktop_dirs.push(PathBuf::from("/usr/local/share/applications"));

    let mut icon_name: Option<String> = None;
    for dir in &desktop_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(icon) = match_desktop_entry(&text, exe_path, exe_key) {
                icon_name = Some(icon);
                break;
            }
        }
        if icon_name.is_some() {
            break;
        }
    }

    let icon_name = icon_name?;
    let icon_path = Path::new(&icon_name);
    if icon_path.is_absolute() {
        return read_valid_icon_file(icon_path);
    }

    let mut icon_roots = Vec::new();
    if let Some(h) = &home {
        icon_roots.push(h.join(".local/share/icons/hicolor"));
    }
    icon_roots.push(PathBuf::from("/usr/share/icons/hicolor"));

    for root in &icon_roots {
        for size in ["64x64", "128x128", "48x48", "32x32"] {
            let candidate = root.join(size).join("apps").join(format!("{icon_name}.png"));
            if let Some(bytes) = read_valid_icon_file(&candidate) {
                return Some(bytes);
            }
        }
    }
    for ext in ["png", "jpg"] {
        let pix = PathBuf::from("/usr/share/pixmaps").join(format!("{icon_name}.{ext}"));
        if let Some(bytes) = read_valid_icon_file(&pix) {
            return Some(bytes);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn match_desktop_entry(text: &str, exe_path: &str, exe_key: &str) -> Option<String> {
    let mut in_entry = false;
    let mut exec_val: Option<&str> = None;
    let mut icon_val: Option<&str> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = line.strip_prefix("Exec=") {
            exec_val = Some(v.trim());
        } else if let Some(v) = line.strip_prefix("Icon=") {
            icon_val = Some(v.trim());
        }
    }
    let exec = exec_val?;
    let icon = icon_val?;
    if icon.is_empty() {
        return None;
    }
    let first_token = exec.split_whitespace().next()?.trim_matches('"');
    let first_key = super::games_db::normalize_exe_key(first_token);
    if first_key == exe_key || (!exe_path.is_empty() && first_token == exe_path) {
        Some(icon.to_string())
    } else {
        None
    }
}

// ── Minimal pure-Rust RGBA downsampler + PNG encoder (zero external crates) ──

#[allow(dead_code)]
fn downsample_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dw * dh * 4) as usize];
    for dy in 0..dh {
        let y0 = (dy as f32 * sh as f32 / dh as f32).floor() as u32;
        let y1 = (((dy + 1) as f32 * sh as f32 / dh as f32).ceil() as u32).clamp(y0 + 1, sh);
        for dx in 0..dw {
            let x0 = (dx as f32 * sw as f32 / dw as f32).floor() as u32;
            let x1 = (((dx + 1) as f32 * sw as f32 / dw as f32).ceil() as u32).clamp(x0 + 1, sw);
            let mut r = 0u32;
            let mut g = 0u32;
            let mut b = 0u32;
            let mut a = 0u32;
            let mut n = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = ((sy * sw + sx) * 4) as usize;
                    r += src[i] as u32;
                    g += src[i + 1] as u32;
                    b += src[i + 2] as u32;
                    a += src[i + 3] as u32;
                    n += 1;
                }
            }
            let di = ((dy * dw + dx) * 4) as usize;
            let n = n.max(1);
            dst[di] = (r / n) as u8;
            dst[di + 1] = (g / n) as u8;
            dst[di + 2] = (b / n) as u8;
            dst[di + 3] = (a / n) as u8;
        }
    }
    dst
}

/// Encode 8-bit RGBA pixels as a valid PNG using stored (uncompressed) zlib blocks.
/// For a 48×48 icon this produces ~9.3 KiB with full alpha transparency and zero extra crates.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    debug_assert_eq!(rgba.len(), (width * height * 4) as usize);

    let row_bytes = (width * 4) as usize;
    let raw_len = height as usize * (1 + row_bytes);
    let mut raw = Vec::with_capacity(raw_len);
    for y in 0..height as usize {
        raw.push(0u8); // filter type 0 (None)
        raw.extend_from_slice(&rgba[y * row_bytes..(y + 1) * row_bytes]);
    }

    // Wrap raw scanlines in a valid RFC 1950 zlib stream with stored DEFLATE blocks.
    let mut zlib = Vec::with_capacity(raw.len() + 16);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: FCHECK so (0x78*256 + 0x01) % 31 == 0
    let mut offset = 0usize;
    while offset < raw.len() || raw.is_empty() {
        let chunk_len = (raw.len() - offset).min(65_535);
        let is_final = offset + chunk_len >= raw.len();
        zlib.push(if is_final { 0x01 } else { 0x00 });
        let len16 = chunk_len as u16;
        let nlen16 = !len16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&nlen16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
        if raw.is_empty() {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::with_capacity(64 + zlib.len());
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type: RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &zlib);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in kind.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_64x64_rgba_png_within_budget() {
        let rgba = vec![0x42u8; 64 * 64 * 4];
        let png = encode_rgba_png(64, 64, &rgba);
        assert!(is_valid_icon_bytes(&png));
        assert!(png.len() < 18 * 1024, "expected < 18 KiB, got {}", png.len());
        // Verify IHDR width/height bytes.
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 64);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 64);
        assert_eq!(png[24], 8);
        assert_eq!(png[25], 6);
    }

    #[test]
    fn rejects_invalid_or_oversized_icons() {
        assert!(!is_valid_icon_bytes(&[]));
        assert!(!is_valid_icon_bytes(b"not an image"));
        assert!(!is_valid_icon_bytes(&vec![0xFF; MAX_ACTIVITY_ICON_BYTES + 1]));
        assert!(is_valid_icon_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]));
    }
}
