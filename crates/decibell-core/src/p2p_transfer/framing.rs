//! In-band batch framing, streaming file I/O, SHA-256 verification, and
//! prefix-hash-verified resume over `ReliableSender` / `ReliableReceiver`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use ring::digest::{Context as Sha256Context, SHA256};

use super::manifest::{
    hash_file_prefix_with_context, validate_remote_manifest, with_part, BatchManifest, LocalBatch,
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
/// Bounded async disk queue depth (16 × 128 KiB = 2 MiB max buffered RAM).
const DISK_QUEUE_DEPTH: usize = 16;

#[derive(Clone, Debug)]
pub struct ProgressUpdate {
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub current_item_index: u32,
    pub current_item_offset: u64,
    /// True on file start/completion transitions so orchestrators update resume offsets immediately.
    pub item_changed: bool,
}

/// Stream a `LocalBatch` over `tx`, honoring a verified resume request from the receiver.
/// Returns the receiver's optional 32-byte Dual Self-HMAC `done_tag` from `CTRL_BATCH_COMPLETE`.
pub fn run_sender_stream(
    tx: &mut ReliableSender,
    batch: &LocalBatch,
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<Option<[u8; 32]>, TransportError> {
    // 1. Wait for receiver's HELLO_RESUME (contains optional resume item/offset + prefix SHA-256).
    let hello = tx.wait_for_ctrl(CTRL_HELLO_RESUME, std::time::Duration::from_secs(15))?;
    let mut resume_item = hello.arg0 as usize;
    let mut resume_offset = hello.arg1;
    let mut resumed_ctx: Option<(usize, u64, Sha256Context)> = None;

    // Validate resume position against local files in a SINGLE pass, keeping the primed
    // SHA-256 context so we don't re-read the resumed prefix a second time.
    if resume_item > batch.manifest.items.len() {
        resume_item = 0;
        resume_offset = 0;
    } else if resume_item < batch.manifest.items.len() && resume_offset > 0 {
        let item = &batch.manifest.items[resume_item];
        let src = &batch.source_paths[resume_item];
        if !item.is_dir && resume_offset <= item.size_bytes && hello.extra.len() == 32 {
            let mut stopped = false;
            match hash_file_prefix_with_context(src, resume_offset, || {
                if tx.is_stopped() {
                    stopped = true;
                    return Err("stopped".into());
                }
                tx.send_keepalive_if_due();
                Ok(())
            }) {
                Ok((h, ctx)) if h.as_slice() == hello.extra.as_slice() => {
                    resumed_ctx = Some((resume_item, resume_offset, ctx));
                }
                _ if stopped => return Err(TransportError::Stopped),
                _ => {
                    resume_offset = 0;
                }
            }
        } else {
            resume_offset = 0;
        }
    }

    // 2. Write stream header + encrypted JSON manifest (as control bytes so manifest size
    //    doesn't pollute file payload `bytes_acked`).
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
    tx.write_control(&header, false)?;

    // Compute baseline already-completed bytes before `resume_item`.
    let initial_completed_bytes: u64 = {
        let mut b: u64 = batch
            .manifest
            .items
            .iter()
            .take(resume_item)
            .filter(|i| !i.is_dir)
            .map(|i| i.size_bytes)
            .sum();
        if resume_item < batch.manifest.items.len() {
            b = b.saturating_add(resume_offset);
        }
        b
    };

    let total_bytes = batch.manifest.total_bytes;
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let initial_acked: u64 = tx.bytes_acked;
    let mut last_base_acked: u64 = tx.bytes_acked;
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

        // Reuse the primed SHA-256 context from prefix verification (single pass!).
        let mut hasher = if let Some((r_idx, r_off, ctx)) = resumed_ctx.take() {
            if r_idx == idx && r_off == start_offset {
                file.seek(SeekFrom::Start(start_offset))
                    .map_err(|e| TransportError::Io(format!("seek '{}': {e}", src_path.display())))?;
                ctx
            } else {
                Sha256Context::new(&SHA256)
            }
        } else {
            let mut h = Sha256Context::new(&SHA256);
            if start_offset > 0 {
                let mut left = start_offset;
                while left > 0 {
                    if tx.is_stopped() {
                        return Err(TransportError::Stopped);
                    }
                    tx.send_keepalive_if_due();
                    let want = (left as usize).min(buf.len());
                    let n = file
                        .read(&mut buf[..want])
                        .map_err(|e| TransportError::Io(format!("read prefix: {e}")))?;
                    if n == 0 {
                        return Err(TransportError::Io("source file truncated during transfer".into()));
                    }
                    h.update(&buf[..n]);
                    left -= n as u64;
                }
            }
            h
        };

        // Send FILE_START record (control bytes).
        let mut start_rec = [0u8; 1 + 4 + 8 + 8];
        start_rec[0] = REC_FILE_START;
        start_rec[1..5].copy_from_slice(&item.index.to_le_bytes());
        start_rec[5..13].copy_from_slice(&start_offset.to_le_bytes());
        start_rec[13..21].copy_from_slice(&item.size_bytes.to_le_bytes());
        tx.write_control(&start_rec, false)?;

        let mut remaining = item.size_bytes.saturating_sub(start_offset);
        let base_acked = tx.bytes_acked;
        last_base_acked = base_acked;
        last_item_idx = item.index;
        last_item_start = start_offset;
        last_item_size = item.size_bytes;

        on_progress(ProgressUpdate {
            transferred_bytes: initial_completed_bytes
                .saturating_add(tx.bytes_acked.saturating_sub(initial_acked))
                .min(total_bytes),
            total_bytes,
            current_item_index: item.index,
            current_item_offset: start_offset,
            item_changed: true,
        });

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
                let total_delta = acked.saturating_sub(initial_acked);
                let transferred = initial_completed_bytes
                    .saturating_add(total_delta)
                    .min(total_bytes);
                let file_delta = acked.saturating_sub(base_acked);
                let item_off = start_offset.saturating_add(file_delta).min(item.size_bytes);
                on_progress(ProgressUpdate {
                    transferred_bytes: transferred,
                    total_bytes,
                    current_item_index: cur_idx,
                    current_item_offset: item_off,
                    item_changed: false,
                });
            })?;
            remaining -= n as u64;
        }

        let digest = hasher.finish();
        let mut end_rec = [0u8; 1 + 4 + 32];
        end_rec[0] = REC_FILE_END;
        end_rec[1..5].copy_from_slice(&item.index.to_le_bytes());
        end_rec[5..37].copy_from_slice(digest.as_ref());
        tx.write_control(&end_rec, false)?;
    }

    // 4. Send BATCH_END with FIN and drain in-flight packets while still reporting
    //    real ACKed progress (crucial for small files whose whole body fits in cwnd).
    tx.write_control(&[REC_BATCH_END], true)?;
    tx.finish(|acked| {
        let total_delta = acked.saturating_sub(initial_acked);
        let transferred = initial_completed_bytes
            .saturating_add(total_delta)
            .min(total_bytes);
        let file_delta = acked.saturating_sub(last_base_acked);
        let item_off = last_item_start.saturating_add(file_delta).min(last_item_size);
        on_progress(ProgressUpdate {
            transferred_bytes: transferred,
            total_bytes,
            current_item_index: last_item_idx,
            current_item_offset: item_off,
            item_changed: false,
        });
    })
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
    /// Set alongside `stop` when cancelling (vs pausing) so `DiskWorker` aborts immediately
    /// instead of flushing queued files to disk.
    pub abort: Option<Arc<AtomicBool>>,
    /// Receiver's precomputed Dual Self-HMAC `done_tag`, emitted in `CTRL_BATCH_COMPLETE`
    /// ONLY after `DiskWorker` verifies SHA-256 and atomically renames every file on disk.
    pub done_receipt_tag: Option<[u8; 32]>,
}

enum DiskCmd {
    StartFile {
        item_idx: u32,
        rel_path: String,
        part_path: PathBuf,
        final_path: PathBuf,
        start_offset: u64,
        pre_hasher: Option<Sha256Context>,
    },
    WriteChunk(Vec<u8>),
    FinishFile {
        expected_hash: [u8; 32],
    },
}

struct DiskWorker {
    tx: Option<mpsc::SyncSender<DiskCmd>>,
    free_rx: mpsc::Receiver<Vec<u8>>,
    done_rx: mpsc::Receiver<()>,
    abort_flag: Arc<AtomicBool>,
    err_flag: Arc<AtomicBool>,
    err_msg: Arc<Mutex<Option<String>>>,
    flushed_pos: Arc<Mutex<(u32, u64)>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DiskWorker {
    fn spawn(initial_item: u32, initial_offset: u64) -> Result<Self, TransportError> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<DiskCmd>(DISK_QUEUE_DEPTH);
        let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(DISK_QUEUE_DEPTH + 2);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        for _ in 0..(DISK_QUEUE_DEPTH + 2) {
            let _ = free_tx.send(Vec::with_capacity(IO_BUF_SIZE));
        }
        let abort_flag = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::new(AtomicBool::new(false));
        let err_msg = Arc::new(Mutex::new(None));
        let flushed_pos = Arc::new(Mutex::new((initial_item, initial_offset)));

        let af = abort_flag.clone();
        let ef = err_flag.clone();
        let em = err_msg.clone();
        let fp = flushed_pos.clone();

        let handle = std::thread::Builder::new()
            .name("p2p-disk-wr".into())
            .spawn(move || {
                let mut active: Option<(u32, String, PathBuf, PathBuf, File, Sha256Context, u64)> = None;
                let fail = |msg: String| {
                    if let Ok(mut guard) = em.lock() {
                        if guard.is_none() {
                            *guard = Some(msg);
                        }
                    }
                    ef.store(true, Ordering::Release);
                };
                let set_pos = |item: u32, off: u64| {
                    if let Ok(mut guard) = fp.lock() {
                        *guard = (item, off);
                    }
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    if af.load(Ordering::Acquire) {
                        break;
                    }
                    if ef.load(Ordering::Acquire) {
                        if let DiskCmd::WriteChunk(buf) = cmd {
                            let _ = free_tx.try_send(buf);
                        }
                        continue;
                    }
                    match cmd {
                        DiskCmd::StartFile {
                            item_idx,
                            rel_path,
                            part_path,
                            final_path,
                            start_offset,
                            pre_hasher,
                        } => {
                            if let Some(parent) = final_path.parent() {
                                if let Err(e) = fs::create_dir_all(parent) {
                                    fail(format!("Create subdir failed: {e}"));
                                    continue;
                                }
                            }
                            let file = match open_part_for_write(&part_path, start_offset) {
                                Ok(f) => f,
                                Err(e) => {
                                    fail(e.to_string());
                                    continue;
                                }
                            };
                            let hasher = match pre_hasher {
                                Some(ctx) => ctx,
                                None => {
                                    let mut ctx = Sha256Context::new(&SHA256);
                                    if start_offset > 0 {
                                        match File::open(&part_path) {
                                            Ok(mut pf) => {
                                                let mut tmp = vec![0u8; IO_BUF_SIZE];
                                                let mut left = start_offset;
                                                let mut ok = true;
                                                while left > 0 {
                                                    if af.load(Ordering::Acquire) {
                                                        ok = false;
                                                        break;
                                                    }
                                                    let want = (left as usize).min(tmp.len());
                                                    match pf.read(&mut tmp[..want]) {
                                                        Ok(0) => {
                                                            fail(".part shorter than start_offset".into());
                                                            ok = false;
                                                            break;
                                                        }
                                                        Ok(n) => {
                                                            ctx.update(&tmp[..n]);
                                                            left -= n as u64;
                                                        }
                                                        Err(e) => {
                                                            fail(format!("Read .part prefix: {e}"));
                                                            ok = false;
                                                            break;
                                                        }
                                                    }
                                                }
                                                if !ok {
                                                    continue;
                                                }
                                            }
                                            Err(e) => {
                                                fail(format!("Open .part prefix: {e}"));
                                                continue;
                                            }
                                        }
                                    }
                                    ctx
                                }
                            };
                            set_pos(item_idx, start_offset);
                            active = Some((
                                item_idx,
                                rel_path,
                                part_path,
                                final_path,
                                file,
                                hasher,
                                start_offset,
                            ));
                        }
                        DiskCmd::WriteChunk(buf) => {
                            if let Some((item_idx, _, _, _, ref mut file, ref mut hasher, ref mut off)) = active {
                                if let Err(e) = file.write_all(&buf) {
                                    fail(format!("Disk write failed: {e}"));
                                } else {
                                    hasher.update(&buf);
                                    *off += buf.len() as u64;
                                    set_pos(item_idx, *off);
                                }
                            }
                            let _ = free_tx.try_send(buf);
                        }
                        DiskCmd::FinishFile { expected_hash } => {
                            let Some((item_idx, rel_path, part_path, final_path, mut file, hasher, _)) =
                                active.take()
                            else {
                                continue;
                            };
                            if let Err(e) = file.flush() {
                                fail(format!("Disk flush failed: {e}"));
                                continue;
                            }
                            drop(file);
                            let digest = hasher.finish();
                            if digest.as_ref() != expected_hash {
                                fail(format!("SHA-256 integrity check failed for '{rel_path}'"));
                                continue;
                            }
                            if let Err(e) = finalize_part_with_retry(&part_path, &final_path) {
                                fail(format!("Finalize file failed: {e}"));
                                continue;
                            }
                            set_pos(item_idx.saturating_add(1), 0);
                        }
                    }
                }
                if let Some((_, _, _, _, mut file, _, _)) = active.take() {
                    let _ = file.flush();
                }
                let _ = done_tx.try_send(());
            })
            .map_err(|e| TransportError::Io(format!("Failed to spawn disk writer thread: {e}")))?;

        Ok(Self {
            tx: Some(cmd_tx),
            free_rx,
            done_rx,
            abort_flag,
            err_flag,
            err_msg,
            flushed_pos,
            handle: Some(handle),
        })
    }

    fn take_error(&self) -> Option<TransportError> {
        if self.err_flag.load(Ordering::Acquire) {
            let msg = self
                .err_msg
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Disk write failed".into());
            return Some(TransportError::Io(msg));
        }
        None
    }

    fn get_buf(&self) -> Vec<u8> {
        self.free_rx
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(IO_BUF_SIZE))
    }

    fn send(&self, mut cmd: DiskCmd, rx: &mut ReliableReceiver) -> Result<(), TransportError> {
        if let Some(err) = self.take_error() {
            return Err(err);
        }
        let Some(tx) = &self.tx else {
            return Ok(());
        };
        loop {
            match tx.try_send(cmd) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(self.take_error().unwrap_or_else(|| {
                        TransportError::Io("Disk writer stopped unexpectedly".into())
                    }));
                }
                Err(mpsc::TrySendError::Full(returned)) => {
                    cmd = returned;
                    if let Some(err) = self.take_error() {
                        return Err(err);
                    }
                    if rx.is_stopped() {
                        return Err(TransportError::Stopped);
                    }
                    rx.send_keepalive_if_due();
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        if let Some(err) = self.take_error() {
            return Err(err);
        }
        Ok(())
    }

    /// Flush remaining queued disk ops and join the worker while periodically pumping
    /// receiver UDP keepalives so slow disk flushes / Defender scans never trigger sender
    /// `PEER_SILENCE_TIMEOUT`.
    fn flush_and_join_with_keepalive(
        mut self,
        rx: &mut ReliableReceiver,
    ) -> ((u32, u64), Result<(), TransportError>) {
        self.tx.take();
        loop {
            match self.done_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    rx.pump_keepalives_nonblocking();
                }
            }
        }
        let join_err = if let Some(h) = self.handle.take() {
            h.join()
                .err()
                .map(|_| TransportError::Io("Disk writer panicked".into()))
        } else {
            None
        };
        let pos = self.flushed_pos();
        let res = if let Some(err) = self.take_error().or(join_err) {
            Err(err)
        } else {
            Ok(())
        };
        (pos, res)
    }

    fn cancel_and_join(mut self) -> ((u32, u64), Result<(), TransportError>) {
        self.abort_flag.store(true, Ordering::Release);
        self.tx.take();
        let join_err = if let Some(h) = self.handle.take() {
            h.join()
                .err()
                .map(|_| TransportError::Io("Disk writer panicked".into()))
        } else {
            None
        };
        let pos = self.flushed_pos();
        let res = match join_err {
            Some(err) => Err(err),
            None => Ok(()),
        };
        (pos, res)
    }

    fn flushed_pos(&self) -> (u32, u64) {
        self.flushed_pos
            .lock()
            .map(|g| *g)
            .unwrap_or((0, 0))
    }
}

impl Drop for DiskWorker {
    fn drop(&mut self) {
        self.abort_flag.store(true, Ordering::Release);
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn finalize_part_with_retry(part_path: &Path, final_path: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..10u32 {
        match fs::rename(part_path, final_path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                last_err = Some(e);
                if retryable && attempt < 9 {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

pub fn run_receiver_stream(
    rx: &mut ReliableReceiver,
    spec: &ReceiverSpec,
    mut on_manifest: impl FnMut(&BatchManifest),
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<BatchManifest, TransportError> {
    // 1. Prepare HELLO_RESUME with prefix SHA-256 in a SINGLE pass, retaining the primed
    //    `Sha256Context` so we don't re-read the `.part` file after receiving FILE_START.
    let mut cached_prefix_ctx: Option<(PathBuf, u64, Sha256Context)> = None;
    let (req_item, req_offset, prefix_hash) = if spec.resume_byte_offset > 0 {
        if let Some(part) = spec.resume_part_path.as_deref() {
            let mut stopped = false;
            match hash_file_prefix_with_context(part, spec.resume_byte_offset, || {
                if rx.is_stopped() {
                    stopped = true;
                    return Err("stopped".into());
                }
                rx.send_keepalive_if_due();
                Ok(())
            }) {
                Ok((h, ctx)) => {
                    cached_prefix_ctx = Some((part.to_path_buf(), spec.resume_byte_offset, ctx));
                    (spec.resume_item_index as u64, spec.resume_byte_offset, h.to_vec())
                }
                Err(_) if stopped => return Err(TransportError::Stopped),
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
    if manifest.is_folder != spec.is_folder {
        return Err(TransportError::Io("Manifest folder flag disagrees with offer".into()));
    }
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

    // Advance `expected_next_idx` to the next non-directory item starting at `resume_item_index`.
    let mut expected_next_idx = (spec.resume_item_index as usize).min(manifest.items.len());
    while expected_next_idx < manifest.items.len() && manifest.items[expected_next_idx].is_dir {
        expected_next_idx += 1;
    }

    // Decouple disk writes, SHA-256 hashing, and Defender-scanned renames onto a dedicated
    // bounded worker so UDP receive stays drained and SO_RCVBUF never overflows.
    let disk = DiskWorker::spawn(expected_next_idx as u32, req_offset)?;

    // 3. Receive records until REC_BATCH_END.
    let res = (|| -> Result<(), TransportError> {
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

                    if item_idx != expected_next_idx {
                        return Err(TransportError::Io(format!(
                            "Unexpected file index {item_idx} (expected {expected_next_idx})"
                        )));
                    }
                    let item = manifest
                        .items
                        .get(item_idx)
                        .ok_or_else(|| TransportError::Io("File index out of bounds".into()))?;
                    let valid_offset = start_offset == 0
                        || (item_idx as u64 == req_item && start_offset == req_offset);
                    if item.is_dir
                        || item.size_bytes != file_size
                        || start_offset > file_size
                        || !valid_offset
                    {
                        return Err(TransportError::Io("File header disagrees with manifest".into()));
                    }

                    let final_path = if spec.is_folder {
                        spec.dest_root.join(&rel_paths[item_idx])
                    } else {
                        spec.dest_root.clone()
                    };
                    let part_path = with_part(&final_path);

                    let pre_hasher = cached_prefix_ctx
                        .take()
                        .and_then(|(p, off, ctx)| (p == part_path && off == start_offset).then_some(ctx));
                    if start_offset > 0 {
                        completed_bytes = completed_bytes.saturating_add(start_offset);
                    }

                    disk.send(
                        DiskCmd::StartFile {
                            item_idx: item_idx as u32,
                            rel_path: item.rel_path.clone(),
                            part_path,
                            final_path,
                            start_offset,
                            pre_hasher,
                        },
                        rx,
                    )?;

                    let (flushed_idx, flushed_off) = disk.flushed_pos();
                    on_progress(ProgressUpdate {
                        transferred_bytes: completed_bytes.min(total_bytes),
                        total_bytes,
                        current_item_index: flushed_idx,
                        current_item_offset: flushed_off,
                        item_changed: true,
                    });

                    let mut remaining = file_size - start_offset;
                    while remaining > 0 {
                        let want = (remaining as usize).min(IO_BUF_SIZE);
                        let mut chunk = disk.get_buf();
                        chunk.resize(want, 0);
                        rx.read_exact(&mut chunk)?;
                        disk.send(DiskCmd::WriteChunk(chunk), rx)?;
                        remaining -= want as u64;
                        completed_bytes = completed_bytes.saturating_add(want as u64);
                        let (flushed_idx, flushed_off) = disk.flushed_pos();
                        on_progress(ProgressUpdate {
                            transferred_bytes: completed_bytes.min(total_bytes),
                            total_bytes,
                            current_item_index: flushed_idx,
                            current_item_offset: flushed_off,
                            item_changed: false,
                        });
                    }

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
                    let mut expected_hash = [0u8; 32];
                    expected_hash.copy_from_slice(&end_rec[5..37]);
                    disk.send(DiskCmd::FinishFile { expected_hash }, rx)?;

                    expected_next_idx = item_idx + 1;
                    while expected_next_idx < manifest.items.len()
                        && manifest.items[expected_next_idx].is_dir
                    {
                        expected_next_idx += 1;
                    }
                    let (flushed_idx, flushed_off) = disk.flushed_pos();
                    on_progress(ProgressUpdate {
                        transferred_bytes: completed_bytes.min(total_bytes),
                        total_bytes,
                        current_item_index: flushed_idx,
                        current_item_offset: flushed_off,
                        item_changed: true,
                    });
                }
                REC_BATCH_END => {
                    if expected_next_idx < manifest.items.len() {
                        return Err(TransportError::Io(
                            "Batch ended before all manifest files were received".into(),
                        ));
                    }
                    return Ok(());
                }
                other => {
                    return Err(TransportError::Io(format!("Unexpected record tag {other:#x}")));
                }
            }
        }
    })();

    // Always flush and join the disk worker so `.part` reflects exact flushed offsets even on
    // pause/stop/error, and ALWAYS report the final flushed position before returning!
    match res {
        Ok(()) => {
            let ((final_idx, final_off), disk_res) = disk.flush_and_join_with_keepalive(rx);
            on_progress(ProgressUpdate {
                transferred_bytes: completed_bytes.min(total_bytes),
                total_bytes,
                current_item_index: final_idx,
                current_item_offset: final_off,
                item_changed: true,
            });
            disk_res?;
            rx.send_batch_complete(spec.done_receipt_tag);
            Ok(manifest)
        }
        Err(err) => {
            let is_abort = matches!(err, TransportError::PeerAborted(_))
                || spec.abort.as_ref().is_some_and(|a| a.load(Ordering::Acquire));
            let ((final_idx, final_off), disk_res) = if is_abort {
                disk.cancel_and_join()
            } else {
                disk.flush_and_join_with_keepalive(rx)
            };
            on_progress(ProgressUpdate {
                transferred_bytes: completed_bytes.min(total_bytes),
                total_bytes,
                current_item_index: final_idx,
                current_item_offset: final_off,
                item_changed: true,
            });
            match disk_res {
                Ok(()) => Err(err),
                Err(disk_err) => {
                    // Surface real disk/SHA-256 failures instead of hiding them behind
                    // a concurrent `Stopped` or `Timeout` so the cursor cannot advance past
                    // a failed file.
                    if matches!(err, TransportError::Stopped | TransportError::Timeout) {
                        Err(disk_err)
                    } else {
                        Err(err)
                    }
                }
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
            run_sender_stream(&mut tx, &batch_tx, |_| {}).unwrap()
        });

        let expected_done_tag = [0x5Au8; 32];
        let mut rx = ReliableReceiver::new(sb, "2".into(), stop, limit);
        let spec = ReceiverSpec {
            dest_root: dst_dir.clone(),
            is_folder: true,
            expected_file_count: batch.manifest.file_count,
            expected_total_bytes: batch.manifest.total_bytes,
            resume_item_index: 0,
            resume_byte_offset: 150_000,
            resume_part_path: Some(part0),
            abort: None,
            done_receipt_tag: Some(expected_done_tag),
        };
        let manifest = run_receiver_stream(&mut rx, &spec, |_| {}, |_| {}).unwrap();
        let got_tag = tx_handle.join().unwrap();

        assert_eq!(got_tag, Some(expected_done_tag));

        assert_eq!(manifest.file_count, 2);
        assert_eq!(fs::read(dst_dir.join("big.bin")).unwrap(), big);
        assert_eq!(fs::read(dst_dir.join("nested").join("note.txt")).unwrap(), b"hello p2p world");
        let _ = fs::remove_dir_all(&root);
    }
}
