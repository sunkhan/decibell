//! In-band batch framing, streaming file I/O, SHA-256 verification, and
//! prefix-hash-verified resume over `ReliableSender` / `ReliableReceiver`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::manifest::{
    hash_file_prefix, validate_remote_manifest, with_part, BatchManifest, LocalBatch,
    MAX_MANIFEST_BYTES,
};
use super::transport::{
    CtrlMessage, ReliableReceiver, ReliableSender, TransportError, CTRL_HELLO_RESUME,
};

const STREAM_MAGIC: &[u8; 6] = b"DBP2P1";
const STREAM_VERSION: u8 = 1;
const REC_FILE_START: u8 = 0x01;
const REC_FILE_END: u8 = 0x02;
const REC_BATCH_END: u8 = 0x03;

const IO_BUF_SIZE: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct ProgressUpdate {
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub current_item_index: u32,
    pub current_item_offset: u64,
}

/// Stream a `LocalBatch` over `tx`, honoring a verified resume request from the receiver.
pub fn run_sender_stream(
    tx: &mut ReliableSender,
    batch: &LocalBatch,
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<(), TransportError> {
    // 1. Wait for receiver's HELLO_RESUME (contains optional resume item/offset + prefix SHA-256).
    let hello = tx.wait_for_ctrl(CTRL_HELLO_RESUME, std::time::Duration::from_secs(15))?;
    let mut resume_item = hello.arg0 as usize;
    let mut resume_offset = hello.arg1;

    // Validate resume position against local files.
    if resume_item > batch.manifest.items.len() {
        resume_item = 0;
        resume_offset = 0;
    } else if resume_item < batch.manifest.items.len() && resume_offset > 0 {
        let item = &batch.manifest.items[resume_item];
        let src = &batch.source_paths[resume_item];
        let valid = !item.is_dir
            && resume_offset <= item.size_bytes
            && hello.extra.len() == 32
            && hash_file_prefix(src, resume_offset)
                .map(|h| h.as_slice() == hello.extra.as_slice())
                .unwrap_or(false);
        if !valid {
            resume_offset = 0;
        }
    }

    // 2. Write stream header + encrypted JSON manifest.
    let manifest_json = serde_json::to_vec(&batch.manifest)
        .map_err(|e| TransportError::Io(format!("manifest encode: {e}")))?;
    if manifest_json.len() > MAX_MANIFEST_BYTES {
        return Err(TransportError::Io("manifest exceeds 16 MiB limit".into()));
    }
    let mut header = Vec::with_capacity(11 + manifest_json.len());
    header.extend_from_slice(STREAM_MAGIC);
    header.push(STREAM_VERSION);
    header.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
    header.extend_from_slice(&manifest_json);
    tx.write_all(&header, false, |_| {})?;

    // Compute baseline already-completed bytes before `resume_item`.
    let mut completed_bytes: u64 = batch
        .manifest
        .items
        .iter()
        .take(resume_item)
        .filter(|i| !i.is_dir)
        .map(|i| i.size_bytes)
        .sum();
    if resume_item < batch.manifest.items.len() {
        completed_bytes = completed_bytes.saturating_add(resume_offset);
    }

    let total_bytes = batch.manifest.total_bytes;
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut last_base_acked: u64 = tx.bytes_acked;
    let mut last_base_completed: u64 = completed_bytes;
    let mut last_item_idx: u32 = resume_item as u32;
    let mut last_item_start: u64 = resume_offset;
    let mut last_item_size: u64 = 0;

    // 3. Stream each file from `resume_item..`.
    for idx in resume_item..batch.manifest.items.len() {
        let item = &batch.manifest.items[idx];
        if item.is_dir {
            continue;
        }
        let src_path = &batch.source_paths[idx];
        let start_offset = if idx == resume_item { resume_offset } else { 0 };
        let mut file = File::open(src_path)
            .map_err(|e| TransportError::Io(format!("open '{}': {e}", src_path.display())))?;

        // Hash prefix [0..start_offset] so the final FILE_END SHA-256 covers the whole file.
        let mut hasher = Sha256::new();
        if start_offset > 0 {
            let mut left = start_offset;
            while left > 0 {
                let want = (left as usize).min(buf.len());
                let n = file
                    .read(&mut buf[..want])
                    .map_err(|e| TransportError::Io(format!("read prefix: {e}")))?;
                if n == 0 {
                    return Err(TransportError::Io("source file truncated during transfer".into()));
                }
                hasher.update(&buf[..n]);
                left -= n as u64;
            }
        }

        // Send FILE_START record.
        let mut start_rec = [0u8; 1 + 4 + 8 + 8];
        start_rec[0] = REC_FILE_START;
        start_rec[1..5].copy_from_slice(&item.index.to_le_bytes());
        start_rec[5..13].copy_from_slice(&start_offset.to_le_bytes());
        start_rec[13..21].copy_from_slice(&item.size_bytes.to_le_bytes());
        tx.write_all(&start_rec, false, |_| {})?;

        let mut remaining = item.size_bytes.saturating_sub(start_offset);
        let base_acked = tx.bytes_acked;
        let base_completed = completed_bytes;
        last_base_acked = base_acked;
        last_base_completed = base_completed;
        last_item_idx = item.index;
        last_item_start = start_offset;
        last_item_size = item.size_bytes;

        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = file
                .read(&mut buf[..want])
                .map_err(|e| TransportError::Io(format!("read '{}': {e}", src_path.display())))?;
            if n == 0 {
                return Err(TransportError::Io("source file shrank during transfer".into()));
            }
            hasher.update(&buf[..n]);
            let cur_idx = item.index;
            tx.write_all(&buf[..n], false, |acked| {
                let delta = acked.saturating_sub(base_acked);
                let transferred = base_completed.saturating_add(delta).min(total_bytes);
                let item_off = start_offset.saturating_add(delta).min(item.size_bytes);
                on_progress(ProgressUpdate {
                    transferred_bytes: transferred,
                    total_bytes,
                    current_item_index: cur_idx,
                    current_item_offset: item_off,
                });
            })?;
            remaining -= n as u64;
        }

        completed_bytes = base_completed.saturating_add(item.size_bytes.saturating_sub(start_offset));
        let digest: [u8; 32] = hasher.finalize().into();
        let mut end_rec = [0u8; 1 + 4 + 32];
        end_rec[0] = REC_FILE_END;
        end_rec[1..5].copy_from_slice(&item.index.to_le_bytes());
        end_rec[5..37].copy_from_slice(&digest);
        tx.write_all(&end_rec, false, |_| {})?;
    }

    // 4. Send BATCH_END with FIN and drain in-flight packets while still reporting
    //    real ACKed progress (crucial for small files whose whole body fits in cwnd).
    tx.write_all(&[REC_BATCH_END], true, |_| {})?;
    tx.finish(|acked| {
        let delta = acked.saturating_sub(last_base_acked);
        let transferred = last_base_completed.saturating_add(delta).min(total_bytes);
        let item_off = last_item_start.saturating_add(delta).min(last_item_size);
        on_progress(ProgressUpdate {
            transferred_bytes: transferred,
            total_bytes,
            current_item_index: last_item_idx,
            current_item_offset: item_off,
        });
    })?;
    Ok(())
}

/// Receive a `BatchManifest` and all its files over `rx`, writing to `dest_root`
/// (which is the final file path for a single file, or the target folder for a batch).
pub struct ReceiverSpec {
    pub dest_root: PathBuf,
    pub is_folder: bool,
    pub expected_file_count: u32,
    pub expected_total_bytes: u64,
    pub resume_item_index: u32,
    pub resume_byte_offset: u64,
    /// Path to the existing `.part` file for `resume_item_index` if resuming.
    pub resume_part_path: Option<PathBuf>,
}

pub fn run_receiver_stream(
    rx: &mut ReliableReceiver,
    spec: &ReceiverSpec,
    mut on_manifest: impl FnMut(&BatchManifest),
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<BatchManifest, TransportError> {
    // 1. Prepare HELLO_RESUME with prefix SHA-256 if resuming a partial file.
    let (req_item, req_offset, prefix_hash) = if spec.resume_byte_offset > 0 {
        if let Some(part) = spec.resume_part_path.as_deref() {
            match hash_file_prefix(part, spec.resume_byte_offset) {
                Ok(h) => (spec.resume_item_index as u64, spec.resume_byte_offset, h.to_vec()),
                Err(_) => (spec.resume_item_index as u64, 0, Vec::new()),
            }
        } else {
            (spec.resume_item_index as u64, 0, Vec::new())
        }
    } else {
        (spec.resume_item_index as u64, 0, Vec::new())
    };

    let hello = CtrlMessage {
        kind: CTRL_HELLO_RESUME,
        arg0: req_item,
        arg1: req_offset,
        extra: prefix_hash,
    };
    rx.handshake_hello(&hello)?;

    // 2. Read and validate stream header + manifest.
    let mut head = [0u8; 11];
    rx.read_exact(&mut head)?;
    if &head[0..6] != STREAM_MAGIC || head[6] != STREAM_VERSION {
        return Err(TransportError::Io("Invalid P2P stream header".into()));
    }
    let manifest_len = u32::from_le_bytes(head[7..11].try_into().unwrap()) as usize;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_BYTES {
        return Err(TransportError::Io("Manifest size out of bounds".into()));
    }
    let mut manifest_bytes = vec![0u8; manifest_len];
    rx.read_exact(&mut manifest_bytes)?;
    let manifest: BatchManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| TransportError::Io(format!("Invalid manifest JSON: {e}")))?;
    let rel_paths = validate_remote_manifest(
        &manifest,
        spec.expected_file_count,
        spec.expected_total_bytes,
    )
    .map_err(TransportError::Io)?;
    on_manifest(&manifest);

    // Ensure destination directories exist (for folder batches).
    if spec.is_folder {
        fs::create_dir_all(&spec.dest_root)
            .map_err(|e| TransportError::Io(format!("Create folder failed: {e}")))?;
        for (item, rel) in manifest.items.iter().zip(rel_paths.iter()) {
            if item.is_dir {
                let d = spec.dest_root.join(rel);
                fs::create_dir_all(&d)
                    .map_err(|e| TransportError::Io(format!("Create dir failed: {e}")))?;
            }
        }
    } else if let Some(parent) = spec.dest_root.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| TransportError::Io(format!("Create parent dir failed: {e}")))?;
    }

    let mut completed_bytes: u64 = manifest
        .items
        .iter()
        .take(spec.resume_item_index as usize)
        .filter(|i| !i.is_dir)
        .map(|i| i.size_bytes)
        .sum();
    let total_bytes = manifest.total_bytes;
    let mut buf = vec![0u8; IO_BUF_SIZE];

    // 3. Receive records until REC_BATCH_END.
    loop {
        let mut tag = [0u8; 1];
        rx.read_exact(&mut tag)?;
        match tag[0] {
            REC_FILE_START => {
                let mut hdr = [0u8; 4 + 8 + 8];
                rx.read_exact(&mut hdr)?;
                let item_idx = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
                let start_offset = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
                let file_size = u64::from_le_bytes(hdr[12..20].try_into().unwrap());

                let item = manifest
                    .items
                    .get(item_idx)
                    .ok_or_else(|| TransportError::Io("File index out of bounds".into()))?;
                if item.is_dir || item.size_bytes != file_size || start_offset > file_size {
                    return Err(TransportError::Io("File header disagrees with manifest".into()));
                }

                let final_path = if spec.is_folder {
                    spec.dest_root.join(&rel_paths[item_idx])
                } else {
                    spec.dest_root.clone()
                };
                if let Some(parent) = final_path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| TransportError::Io(format!("Create subdir failed: {e}")))?;
                }
                let part_path = with_part(&final_path);

                let mut file = open_part_for_write(&part_path, start_offset)?;
                let mut hasher = Sha256::new();
                if start_offset > 0 {
                    // Hash existing prefix so we can verify full-file SHA-256 at FILE_END.
                    let mut prefix_f = File::open(&part_path)
                        .map_err(|e| TransportError::Io(format!("Open .part prefix: {e}")))?;
                    let mut left = start_offset;
                    while left > 0 {
                        let want = (left as usize).min(buf.len());
                        let n = prefix_f
                            .read(&mut buf[..want])
                            .map_err(|e| TransportError::Io(format!("Read .part prefix: {e}")))?;
                        if n == 0 {
                            return Err(TransportError::Io(".part shorter than start_offset".into()));
                        }
                        hasher.update(&buf[..n]);
                        left -= n as u64;
                    }
                    completed_bytes = completed_bytes.saturating_add(start_offset);
                }

                let mut remaining = file_size - start_offset;
                let mut current_off = start_offset;
                while remaining > 0 {
                    let want = (remaining as usize).min(buf.len());
                    rx.read_exact(&mut buf[..want])?;
                    file.write_all(&buf[..want])
                        .map_err(|e| TransportError::Io(format!("Disk write failed: {e}")))?;
                    hasher.update(&buf[..want]);
                    remaining -= want as u64;
                    current_off += want as u64;
                    completed_bytes = completed_bytes.saturating_add(want as u64);
                    on_progress(ProgressUpdate {
                        transferred_bytes: completed_bytes.min(total_bytes),
                        total_bytes,
                        current_item_index: item_idx as u32,
                        current_item_offset: current_off,
                    });
                }
                file.flush()
                    .map_err(|e| TransportError::Io(format!("Disk flush failed: {e}")))?;
                drop(file);

                // Expect matching REC_FILE_END with SHA-256.
                let mut end_rec = [0u8; 1 + 4 + 32];
                rx.read_exact(&mut end_rec)?;
                if end_rec[0] != REC_FILE_END {
                    return Err(TransportError::Io("Expected FILE_END record".into()));
                }
                let end_idx = u32::from_le_bytes(end_rec[1..5].try_into().unwrap()) as usize;
                if end_idx != item_idx {
                    return Err(TransportError::Io("FILE_END index mismatch".into()));
                }
                let actual_hash: [u8; 32] = hasher.finalize().into();
                if actual_hash != end_rec[5..37] {
                    return Err(TransportError::Io(format!(
                        "SHA-256 integrity check failed for '{}'",
                        item.rel_path
                    )));
                }
                // Atomic finalize: rename `.part` → final destination.
                if final_path.exists() {
                    let _ = fs::remove_file(&final_path);
                }
                fs::rename(&part_path, &final_path)
                    .map_err(|e| TransportError::Io(format!("Finalize file failed: {e}")))?;
                on_progress(ProgressUpdate {
                    transferred_bytes: completed_bytes.min(total_bytes),
                    total_bytes,
                    current_item_index: (item_idx + 1) as u32,
                    current_item_offset: 0,
                });
            }
            REC_BATCH_END => {
                rx.send_batch_complete();
                return Ok(manifest);
            }
            other => {
                return Err(TransportError::Io(format!("Unexpected record tag {other:#x}")));
            }
        }
    }
}

fn open_part_for_write(part_path: &Path, start_offset: u64) -> Result<File, TransportError> {
    if start_offset == 0 {
        File::create(part_path)
            .map_err(|e| TransportError::Io(format!("Create .part failed: {e}")))
    } else {
        let mut f = OpenOptions::new()
            .write(true)
            .open(part_path)
            .map_err(|e| TransportError::Io(format!("Open .part for resume failed: {e}")))?;
        f.set_len(start_offset)
            .map_err(|e| TransportError::Io(format!("Truncate .part failed: {e}")))?;
        f.seek(SeekFrom::Start(start_offset))
            .map_err(|e| TransportError::Io(format!("Seek .part failed: {e}")))?;
        Ok(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::media_socket::{MediaSocket, SocketKeys};
    use crate::p2p_transfer::manifest::scan_local_paths;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Arc;

    fn mirrored() -> (Arc<MediaSocket>, Arc<MediaSocket>) {
        let ka = SocketKeys { tx_key: [0x33; 32], rx_key: [0x44; 32], tx_salt: [3; 4], rx_salt: [4; 4] };
        let kb = SocketKeys { tx_key: [0x44; 32], rx_key: [0x33; 32], tx_salt: [4; 4], rx_salt: [3; 4] };
        let a = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), ka, "1"));
        let b = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), kb, "2"));
        let aa = a.local_addr().unwrap();
        let ba = b.local_addr().unwrap();
        a.set_peer(ba);
        b.set_peer(aa);
        (a, b)
    }

    #[test]
    fn end_to_end_folder_transfer_and_resume() {
        let root = std::env::temp_dir().join(format!("decibell_p2p_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src_dir = root.join("src_folder");
        let dst_dir = root.join("dst_folder");
        fs::create_dir_all(src_dir.join("nested")).unwrap();
        let big: Vec<u8> = (0..300_000).map(|i| (i * 17 % 251) as u8).collect();
        fs::write(src_dir.join("big.bin"), &big).unwrap();
        fs::write(src_dir.join("nested").join("note.txt"), b"hello p2p world").unwrap();

        let batch = scan_local_paths(std::slice::from_ref(&src_dir)).unwrap();
        let (sa, sb) = mirrored();
        let stop = Arc::new(AtomicBool::new(false));
        let limit = Arc::new(AtomicU64::new(0));

        // Pre-seed a valid half-downloaded `.part` for item 0 (`big.bin`) to test verified resume!
        fs::create_dir_all(&dst_dir).unwrap();
        let part0 = with_part(&dst_dir.join("big.bin"));
        fs::write(&part0, &big[..150_000]).unwrap();

        let batch_tx = batch.clone();
        let stop_tx = stop.clone();
        let limit_tx = limit.clone();
        let tx_handle = std::thread::spawn(move || {
            let mut tx = ReliableSender::new(sa, "1".into(), stop_tx, limit_tx);
            run_sender_stream(&mut tx, &batch_tx, |_| {}).unwrap();
        });

        let mut rx = ReliableReceiver::new(sb, "2".into(), stop, limit);
        let spec = ReceiverSpec {
            dest_root: dst_dir.clone(),
            is_folder: true,
            expected_file_count: batch.manifest.file_count,
            expected_total_bytes: batch.manifest.total_bytes,
            resume_item_index: 0,
            resume_byte_offset: 150_000,
            resume_part_path: Some(part0),
        };
        let manifest = run_receiver_stream(&mut rx, &spec, |_| {}, |_| {}).unwrap();
        tx_handle.join().unwrap();

        assert_eq!(manifest.file_count, 2);
        assert_eq!(fs::read(dst_dir.join("big.bin")).unwrap(), big);
        assert_eq!(fs::read(dst_dir.join("nested").join("note.txt")).unwrap(), b"hello p2p world");
        let _ = fs::remove_dir_all(&root);
    }
}
