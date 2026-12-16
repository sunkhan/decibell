//! Self-extracting solid Zstd payload appended to `decibell-setup.exe`.
//!
//! Layout of a packed installer executable:
//! ```text
//! [ stub executable bytes (0 .. payload_offset) ]
//! [ zstd-compressed solid stream (payload_offset .. payload_offset + payload_len) ]
//! [ 64-byte Trailer ]
//! ```
//!
//! Inside the decompressed stream:
//! ```text
//! repeated:
//!   u32 path_len (little-endian, > 0)
//!   u8[path_len] UTF-8 relative path using `/` separators (validated against path traversal)
//!   u64 file_len (little-endian)
//!   u8[file_len] file bytes
//! terminator:
//!   u32 0
//! ```
//!
//! When installing, copying `self_exe[0..trailer.payload_offset]` writes the exact uninstaller
//! binary (`Uninstall Decibell.exe`) with no payload attached.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};

pub const MAGIC: &[u8; 16] = b"DECIBELL_SFX_V01";
pub const TRAILER_SIZE: usize = 64;
const VERSION_FIELD_LEN: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trailer {
    pub payload_offset: u64,
    pub payload_len: u64,
    pub total_uncompressed_bytes: u64,
    pub file_count: u32,
    pub version: String,
}

impl Trailer {
    pub fn to_bytes(&self) -> Result<[u8; TRAILER_SIZE]> {
        let ver_bytes = self.version.as_bytes();
        ensure!(
            ver_bytes.len() <= VERSION_FIELD_LEN,
            "version string {:?} exceeds {VERSION_FIELD_LEN} bytes",
            self.version
        );
        let mut buf = [0u8; TRAILER_SIZE];
        buf[0..8].copy_from_slice(&self.payload_offset.to_le_bytes());
        buf[8..16].copy_from_slice(&self.payload_len.to_le_bytes());
        buf[16..24].copy_from_slice(&self.total_uncompressed_bytes.to_le_bytes());
        buf[24..28].copy_from_slice(&self.file_count.to_le_bytes());
        buf[28..28 + ver_bytes.len()].copy_from_slice(ver_bytes);
        buf[48..64].copy_from_slice(MAGIC);
        Ok(buf)
    }

    pub fn from_bytes(buf: &[u8; TRAILER_SIZE]) -> Option<Self> {
        if &buf[48..64] != MAGIC {
            return None;
        }
        let payload_offset = u64::from_le_bytes(buf[0..8].try_into().ok()?);
        let payload_len = u64::from_le_bytes(buf[8..16].try_into().ok()?);
        let total_uncompressed_bytes = u64::from_le_bytes(buf[16..24].try_into().ok()?);
        let file_count = u32::from_le_bytes(buf[24..28].try_into().ok()?);
        let ver_slice = &buf[28..48];
        let ver_end = ver_slice.iter().position(|&b| b == 0).unwrap_or(ver_slice.len());
        let version = std::str::from_utf8(&ver_slice[..ver_end]).ok()?.to_string();
        Some(Self {
            payload_offset,
            payload_len,
            total_uncompressed_bytes,
            file_count,
            version,
        })
    }
}

/// Inspects `exe_path` and returns its [`Trailer`] if a Decibell SFX payload is appended.
/// Returns `Ok(None)` when `exe_path` is a bare stub (i.e., running as the uninstaller).
pub fn read_trailer(exe_path: &Path) -> Result<Option<Trailer>> {
    let mut file = File::open(exe_path)
        .with_context(|| format!("failed to open {}", exe_path.display()))?;
    let len = file.metadata()?.len();
    if len < TRAILER_SIZE as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(TRAILER_SIZE as i64)))?;
    let mut buf = [0u8; TRAILER_SIZE];
    file.read_exact(&mut buf)?;
    let Some(trailer) = Trailer::from_bytes(&buf) else {
        return Ok(None);
    };
    let expected_end = trailer
        .payload_offset
        .checked_add(trailer.payload_len)
        .and_then(|n| n.checked_add(TRAILER_SIZE as u64));
    if expected_end != Some(len) {
        bail!(
            "installer payload trailer mismatch (offset={}, len={}, file_size={len})",
            trailer.payload_offset,
            trailer.payload_len
        );
    }
    Ok(Some(trailer))
}

/// Packs `stub_exe` + every file under `stage_dir` into `out_exe` with solid Zstd compression.
pub fn pack(
    stub_exe: &Path,
    stage_dir: &Path,
    version: &str,
    compression_level: i32,
    out_exe: &Path,
) -> Result<Trailer> {
    let mut files = Vec::new();
    collect_files(stage_dir, stage_dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    ensure!(!files.is_empty(), "stage directory {} is empty", stage_dir.display());

    if let Some(parent) = out_exe.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut out = BufWriter::new(
        File::create(out_exe)
            .with_context(|| format!("failed to create {}", out_exe.display()))?,
    );

    // 1. Copy bare stub executable bytes (strip any prior payload if stub was already packed).
    let stub_len = match read_trailer(stub_exe)? {
        Some(existing) => existing.payload_offset,
        None => fs::metadata(stub_exe)?.len(),
    };
    {
        let mut stub_in = File::open(stub_exe)
            .with_context(|| format!("failed to open stub {}", stub_exe.display()))?;
        let copied = io::copy(&mut Read::by_ref(&mut stub_in).take(stub_len), &mut out)?;
        ensure!(copied == stub_len, "short copy of stub executable");
    }
    out.flush()?;
    let payload_offset = stub_len;

    // 2. Write zstd-compressed solid archive stream.
    let mut total_uncompressed_bytes = 0u64;
    let file_count = u32::try_from(files.len()).context("too many files in payload")?;
    let mut counting = CountingWriter::new(out);
    {
        let mut encoder = zstd::stream::write::Encoder::new(&mut counting, compression_level)
            .context("failed to initialize zstd encoder")?;
        let mut copy_buf = vec![0u8; 64 * 1024];
        for (rel, full) in &files {
            validate_rel_path(rel)?;
            let meta = fs::metadata(full)?;
            let size = meta.len();
            let rel_bytes = rel.as_bytes();
            let rel_len = u32::try_from(rel_bytes.len()).context("path too long")?;
            encoder.write_all(&rel_len.to_le_bytes())?;
            encoder.write_all(rel_bytes)?;
            encoder.write_all(&size.to_le_bytes())?;

            let mut src = File::open(full)
                .with_context(|| format!("failed to open staged file {}", full.display()))?;
            let mut remaining = size;
            while remaining > 0 {
                let want = copy_buf.len().min(remaining as usize);
                let n = src.read(&mut copy_buf[..want])?;
                ensure!(n > 0, "unexpected EOF reading {}", full.display());
                encoder.write_all(&copy_buf[..n])?;
                remaining -= n as u64;
            }
            total_uncompressed_bytes = total_uncompressed_bytes
                .checked_add(size)
                .context("payload byte count overflow")?;
        }
        encoder.write_all(&0u32.to_le_bytes())?;
        encoder.finish().context("failed to finish zstd stream")?;
    }
    let payload_len = counting.written;
    let mut out = counting.into_inner();

    // 3. Append 64-byte trailer.
    let trailer = Trailer {
        payload_offset,
        payload_len,
        total_uncompressed_bytes,
        file_count,
        version: version.to_string(),
    };
    out.write_all(&trailer.to_bytes()?)?;
    out.flush()?;
    Ok(trailer)
}

/// Progress snapshot reported while extracting files.
#[derive(Debug, Clone)]
pub struct ExtractProgress {
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_file: String,
}

/// Extracts the solid Zstd payload embedded in `exe_path` into `dest_dir`.
pub fn extract(
    exe_path: &Path,
    trailer: &Trailer,
    dest_dir: &Path,
    mut on_progress: impl FnMut(&ExtractProgress),
) -> Result<()> {
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("failed to create install directory {}", dest_dir.display()))?;

    let mut file = File::open(exe_path)
        .with_context(|| format!("failed to open installer {}", exe_path.display()))?;
    file.seek(SeekFrom::Start(trailer.payload_offset))?;
    let bounded = BufReader::with_capacity(64 * 1024, file.take(trailer.payload_len));
    let mut decoder = zstd::stream::read::Decoder::new(bounded)
        .context("failed to initialize zstd decoder")?;

    let mut bytes_done = 0u64;
    let mut copy_buf = vec![0u8; 64 * 1024];
    let mut len_buf = [0u8; 4];
    let mut size_buf = [0u8; 8];

    loop {
        decoder
            .read_exact(&mut len_buf)
            .context("truncated installer archive header")?;
        let path_len = u32::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break;
        }
        ensure!(path_len <= 4096, "invalid path length in installer archive");
        let mut path_bytes = vec![0u8; path_len];
        decoder.read_exact(&mut path_bytes)?;
        let rel = String::from_utf8(path_bytes).context("non-UTF-8 path in installer archive")?;
        validate_rel_path(&rel)?;

        decoder.read_exact(&mut size_buf)?;
        let mut remaining = u64::from_le_bytes(size_buf);

        let target = dest_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        let display_name = Path::new(&rel)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.clone());
        on_progress(&ExtractProgress {
            bytes_done,
            bytes_total: trailer.total_uncompressed_bytes,
            current_file: display_name.clone(),
        });

        let mut dst = BufWriter::with_capacity(
            64 * 1024,
            File::create(&target)
                .with_context(|| format!("failed to write {}", target.display()))?,
        );
        let mut last_report = bytes_done;
        while remaining > 0 {
            let want = copy_buf.len().min(remaining as usize);
            let n = decoder.read(&mut copy_buf[..want])?;
            ensure!(n > 0, "truncated file data for {rel}");
            dst.write_all(&copy_buf[..n])?;
            remaining -= n as u64;
            bytes_done += n as u64;
            if bytes_done - last_report >= 256 * 1024 {
                last_report = bytes_done;
                on_progress(&ExtractProgress {
                    bytes_done,
                    bytes_total: trailer.total_uncompressed_bytes,
                    current_file: display_name.clone(),
                });
            }
        }
        dst.flush()?;
    }

    on_progress(&ExtractProgress {
        bytes_done: trailer.total_uncompressed_bytes,
        bytes_total: trailer.total_uncompressed_bytes,
        current_file: String::new(),
    });
    Ok(())
}

/// Copies the bare stub portion (`0..trailer.payload_offset`) of `exe_path` to `dest_exe`
/// so it serves as `Uninstall Decibell.exe` without the ~40 MB installer payload.
pub fn write_uninstaller_stub(exe_path: &Path, trailer: &Trailer, dest_exe: &Path) -> Result<()> {
    let mut src = File::open(exe_path)?;
    let mut dst = BufWriter::new(
        File::create(dest_exe)
            .with_context(|| format!("failed to create {}", dest_exe.display()))?,
    );
    let copied = io::copy(&mut Read::by_ref(&mut src).take(trailer.payload_offset), &mut dst)?;
    ensure!(copied == trailer.payload_offset, "short copy writing uninstaller stub");
    dst.flush()?;
    Ok(())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .context("strip_prefix failed")?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn validate_rel_path(rel: &str) -> Result<()> {
    ensure!(!rel.is_empty(), "empty path in payload");
    ensure!(
        !rel.starts_with('/') && !rel.starts_with('\\') && !rel.contains(':'),
        "absolute or drive-qualified path rejected: {rel:?}"
    );
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("unsafe path component in payload: {rel:?}"),
        }
    }
    Ok(())
}

struct CountingWriter<W> {
    inner: W,
    written: u64,
}

impl<W> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_extract_and_uninstaller_stub_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("stub.exe");
        let stub_bytes = b"MZ_FAKE_STUB_EXECUTABLE_BYTES_1234567890";
        fs::write(&stub, stub_bytes).unwrap();

        let stage = tmp.path().join("stage");
        fs::create_dir_all(stage.join("resources")).unwrap();
        fs::create_dir_all(stage.join("licenses")).unwrap();
        fs::write(stage.join("decibell.exe"), vec![0xABu8; 128 * 1024]).unwrap();
        fs::write(stage.join("resources/install.json"), br#"{"kind":"nsis","version":"0.9.1"}"#).unwrap();
        fs::write(stage.join("licenses/THIRD_PARTY_LICENSES.md"), b"MIT License").unwrap();

        let packed = tmp.path().join("Decibell-0.9.1-x64-setup.exe");
        let trailer = pack(&stub, &stage, "0.9.1", 3, &packed).unwrap();
        assert_eq!(trailer.payload_offset, stub_bytes.len() as u64);
        assert_eq!(trailer.file_count, 3);
        assert_eq!(trailer.version, "0.9.1");

        // Bare stub reports no trailer; packed installer reports matching trailer.
        assert_eq!(read_trailer(&stub).unwrap(), None);
        let read_back = read_trailer(&packed).unwrap().expect("trailer present");
        assert_eq!(read_back, trailer);

        // Extract and verify contents + monotonic progress.
        let dest = tmp.path().join("installed");
        let mut last_done = 0u64;
        extract(&packed, &read_back, &dest, |p| {
            assert!(p.bytes_done >= last_done);
            last_done = p.bytes_done;
        })
        .unwrap();
        assert_eq!(last_done, trailer.total_uncompressed_bytes);
        assert_eq!(fs::read(dest.join("decibell.exe")).unwrap(), vec![0xABu8; 128 * 1024]);
        assert_eq!(
            fs::read_to_string(dest.join("resources/install.json")).unwrap(),
            r#"{"kind":"nsis","version":"0.9.1"}"#
        );

        // Uninstaller stub equals original bare stub and has no payload trailer.
        let uninst = dest.join("Uninstall Decibell.exe");
        write_uninstaller_stub(&packed, &read_back, &uninst).unwrap();
        assert_eq!(fs::read(&uninst).unwrap(), stub_bytes);
        assert_eq!(read_trailer(&uninst).unwrap(), None);
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(validate_rel_path("../evil.dll").is_err());
        assert!(validate_rel_path("/abs/path").is_err());
        assert!(validate_rel_path("C:drive.exe").is_err());
        assert!(validate_rel_path("resources/install.json").is_ok());
    }
}
