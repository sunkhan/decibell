//! Pure-Rust ISO BMFF (MP4) faststart muxer and lossless video-sample reader for stream clips.
//!
//! Muxes Decibell's native compressed stream payloads — H.264 (Annex B → `avc1`/`avcC`),
//! HEVC (Annex B → `hvc1`/`hvcC`), or AV1 (OBU temporal units → `av01`/`av1C`) — alongside
//! 0 to 3 Opus (`Opus`/`dOps`, 48 kHz stereo, 20 ms frames) audio tracks into a standard
//! faststart MP4 (`ftyp` + `moov` + `mdat`).
//!
//! No external FFmpeg muxer is required (Decibell's vendored FFmpeg prefix is built with
//! `--disable-everything` and no muxers), and `read_video_slice` reads back GOP-aligned
//! sample ranges from a saved MP4 on disk so the Clip Trimmer can re-mux without holding
//! duplicate video buffers in RAM.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

/// MPEG standard 90 kHz video clock (exact for 5, 15, 24, 25, 30, 60, 120 fps).
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Opus native 48 kHz audio clock.
pub const AUDIO_TIMESCALE: u32 = 48_000;
/// Standard libopus 48 kHz lookahead pre-skip (6.5 ms = 312 samples).
pub const OPUS_PRE_SKIP: u16 = 312;
/// 20 ms Opus frame duration at 48 kHz.
pub const OPUS_FRAME_SAMPLES: u32 = 960;
/// Target interleaving chunk duration for `mdat` (240 ms). Interleaving audio and video
/// chunks keeps sequential HTTP range streaming smooth and prevents bounded-stash demux
/// deadlocks on 60–120 fps clips.
const INTERLEAVE_CHUNK_US: u64 = 240_000;
/// 12 × 20 ms Opus packets = 240 ms per audio chunk.
const AUDIO_PACKETS_PER_CHUNK: usize = 12;

/// Supported compressed video codecs matching Decibell's wire codec bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipVideoCodec {
    H264,
    Hevc,
    Av1,
}

impl ClipVideoCodec {
    pub fn from_wire_byte(byte: u8) -> Option<Self> {
        match byte {
            1 | 2 => Some(Self::H264),
            3 => Some(Self::Hevc),
            4 => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn sample_entry_tag(self) -> [u8; 4] {
        match self {
            Self::H264 => *b"avc1",
            Self::Hevc => *b"hvc1",
            Self::Av1 => *b"av01",
        }
    }

    pub fn config_box_tag(self) -> [u8; 4] {
        match self {
            Self::H264 => *b"avcC",
            Self::Hevc => *b"hvcC",
            Self::Av1 => *b"av1C",
        }
    }
}

/// One compressed video frame in Decibell's wire format (Annex B or HVCC for H.264/HEVC,
/// OBU temporal unit for AV1). Uses `Arc<[u8]>` so clip snapshotting does zero byte copies.
#[derive(Debug, Clone)]
pub struct VideoInputFrame {
    /// Monotonic presentation timestamp in microseconds (relative to clip start or epoch).
    pub pts_us: i64,
    pub is_keyframe: bool,
    pub data: Arc<[u8]>,
    /// Optional out-of-band codec description bytes (parameter sets / `hvcC` / `av1C` / sequence header).
    pub description: Option<Arc<[u8]>>,
}

/// One Opus audio track (48 kHz stereo, 20 ms packets).
#[derive(Debug, Clone)]
pub struct OpusAudioTrack {
    /// Human-readable track name written into `hdlr` (e.g. `"Mixed Audio"`, `"Stream Audio"`, `"Voice Chat"`).
    pub name: String,
    /// Ordered 20 ms Opus packets starting at `t = 0`.
    pub packets: Vec<Vec<u8>>,
}

/// Pre-formatted MP4 video track (samples already in MP4 format, with codec config box bytes).
/// Produced either by converting raw [`VideoInputFrame`]s or by [`read_video_slice`] from an
/// existing MP4 file on disk.
#[derive(Debug, Clone)]
pub struct FormattedVideoTrack {
    pub entry_tag: [u8; 4],
    pub config_tag: [u8; 4],
    pub config_payload: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub timescale: u32,
    pub samples: Vec<FormattedVideoSample>,
}

#[derive(Debug, Clone)]
pub struct FormattedVideoSample {
    /// Duration in track timescale ticks.
    pub duration: u32,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Sample-table metadata for a video track (no compressed payload bytes held in RAM).
#[derive(Debug, Clone)]
pub struct VideoTrackMeta {
    pub entry_tag: [u8; 4],
    pub config_tag: [u8; 4],
    pub config_payload: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub timescale: u32,
    pub durations: Vec<u32>,
    pub sizes: Vec<u32>,
    pub is_key: Vec<bool>,
}

/// Metadata for a GOP-aligned trimmed video slice inside an existing MP4 file on disk.
/// Allows streaming the selected byte ranges straight to a destination MP4 without loading
/// hundreds of megabytes into RAM or doing per-sample syscalls.
#[derive(Debug, Clone)]
pub struct TrimmedVideoMeta {
    pub meta: VideoTrackMeta,
    /// Absolute file byte offset in the source MP4 for each selected sample.
    pub sample_offsets: Vec<u64>,
    /// Keyframe timestamps in milliseconds relative to `actual_start_us`.
    pub keyframe_ms: Vec<u64>,
    /// Actual snapped start offset in microseconds (at the chosen keyframe ≤ requested start).
    pub actual_start_us: u64,
    /// Actual end offset in microseconds.
    pub actual_end_us: u64,
    /// Total duration of the original source MP4 in microseconds.
    pub source_duration_us: u64,
}

/// Result of reading a trimmed GOP-aligned video slice from an existing MP4 file.
#[derive(Debug, Clone)]
pub struct TrimmedVideoSlice {
    pub track: FormattedVideoTrack,
    /// Actual snapped start offset in microseconds (at the chosen keyframe ≤ requested start).
    pub actual_start_us: u64,
    /// Actual end offset in microseconds.
    pub actual_end_us: u64,
    /// Total duration of the original source MP4 in microseconds.
    pub source_duration_us: u64,
}

/// Stream raw wire-format video frames directly into a faststart MP4 file (`ftyp` + `moov` + `mdat`)
/// in two passes (pass 1 computes exact formatted sample sizes with 0 payload allocations; pass 2
/// writes formatted frames directly into a 256 KiB `BufWriter`).
pub fn write_mp4(
    dest: &Path,
    codec: ClipVideoCodec,
    width: u32,
    height: u32,
    frames: &[VideoInputFrame],
    audio_tracks: &[OpusAudioTrack],
) -> Result<u64, String> {
    let first_key = frames
        .iter()
        .position(|f| f.is_keyframe)
        .ok_or_else(|| "clip buffer contains no keyframe".to_string())?;
    let slice = &frames[first_key..];
    if slice.is_empty() {
        return Err("clip buffer contains no frames after keyframe".into());
    }

    let config_payload = extract_codec_config(codec, slice)?;
    let prefer_lp = codec == ClipVideoCodec::Hevc
        && slice
            .iter()
            .any(|f| f.description.as_deref().is_some_and(is_iso_hvcc));
    let durations = compute_video_durations_ticks(slice);
    let mut sizes = Vec::with_capacity(slice.len());
    let mut is_key = Vec::with_capacity(slice.len());
    for frame in slice {
        let sz = formatted_frame_len(codec, &frame.data, prefer_lp);
        sizes.push(sz.min(u32::MAX as usize) as u32);
        is_key.push(frame.is_keyframe);
    }

    let meta = VideoTrackMeta {
        entry_tag: codec.sample_entry_tag(),
        config_tag: codec.config_box_tag(),
        config_payload,
        width: width.clamp(16, u16::MAX as u32) as u16,
        height: height.clamp(16, u16::MAX as u32) as u16,
        timescale: VIDEO_TIMESCALE,
        durations,
        sizes,
        is_key,
    };

    write_mp4_with_video_writer(dest, &meta, audio_tracks, |start, count, writer| {
        for frame in &slice[start..start + count] {
            write_formatted_frame(codec, &frame.data, prefer_lp, writer)?;
        }
        Ok(())
    })
}

/// Stream a GOP-aligned trimmed video slice from `source_path` directly into `dest` alongside
/// `audio_tracks`, collapsing contiguous samples into large sequential reads/writes with a
/// single 256 KiB buffer (0 MiB video RAM, minimal syscalls).
pub fn write_trimmed_mp4(
    source_path: &Path,
    dest: &Path,
    trimmed: &TrimmedVideoMeta,
    audio_tracks: &[OpusAudioTrack],
) -> Result<u64, String> {
    let mut src = File::open(source_path)
        .map_err(|e| format!("open source {}: {e}", source_path.display()))?;
    let mut copy_buf = vec![0u8; 256 * 1024];

    write_mp4_with_video_writer(dest, &trimmed.meta, audio_tracks, |start, count, writer| {
        // Merge adjacent contiguous samples within this chunk into sequential byte ranges.
        let mut idx = start;
        let end = start + count;
        while idx < end {
            let run_start = trimmed.sample_offsets[idx];
            let mut run_len = trimmed.meta.sizes[idx] as u64;
            idx += 1;
            while idx < end && trimmed.sample_offsets[idx] == run_start + run_len {
                run_len += trimmed.meta.sizes[idx] as u64;
                idx += 1;
            }
            if run_len == 0 {
                continue;
            }
            src.seek(SeekFrom::Start(run_start))
                .map_err(|e| format!("seek source MP4: {e}"))?;
            let mut remaining = run_len;
            while remaining > 0 {
                let want = (remaining as usize).min(copy_buf.len());
                src.read_exact(&mut copy_buf[..want])
                    .map_err(|e| format!("read source MP4: {e}"))?;
                writer
                    .write_all(&copy_buf[..want])
                    .map_err(|e| format!("write trimmed video: {e}"))?;
                remaining -= want as u64;
            }
        }
        Ok(())
    })
}

/// Write a pre-formatted video track + 0..N Opus audio tracks into a faststart MP4 file
/// (`ftyp` + `moov` + `mdat`). Returns the written file size in bytes.
pub fn write_formatted_mp4(
    dest: &Path,
    video: &FormattedVideoTrack,
    audio_tracks: &[OpusAudioTrack],
) -> Result<u64, String> {
    let meta = VideoTrackMeta {
        entry_tag: video.entry_tag,
        config_tag: video.config_tag,
        config_payload: video.config_payload.clone(),
        width: video.width,
        height: video.height,
        timescale: video.timescale,
        durations: video.samples.iter().map(|s| s.duration).collect(),
        sizes: video.samples.iter().map(|s| s.data.len() as u32).collect(),
        is_key: video.samples.iter().map(|s| s.is_keyframe).collect(),
    };
    write_mp4_with_video_writer(dest, &meta, audio_tracks, |start, count, writer| {
        for s in &video.samples[start..start + count] {
            writer
                .write_all(&s.data)
                .map_err(|e| format!("write video sample: {e}"))?;
        }
        Ok(())
    })
}

#[derive(Clone, Copy)]
struct TrackChunk {
    count: usize,
    mdat_rel: u64,
}

enum MdatItem {
    Video { start: usize, count: usize },
    Audio { track_idx: usize, start: usize, count: usize },
}

struct InterleavePlan {
    video_chunks: Vec<TrackChunk>,
    audio_chunks: Vec<Vec<TrackChunk>>,
    mdat_items: Vec<MdatItem>,
    mdat_len: u64,
}

/// Partition video and audio tracks into ~500 ms chunks and interleave them in timestamp
/// order inside `mdat` (placing audio slightly before video at equal timestamps so every
/// demuxer receives audio immediately without seeking to the end of the file).
fn plan_interleaved_chunks(
    video: &VideoTrackMeta,
    active_audio: &[&OpusAudioTrack],
) -> InterleavePlan {
    let ts = video.timescale.max(1) as u64;
    let target_ticks = ((ts as u128 * INTERLEAVE_CHUNK_US as u128) / 1_000_000).max(1) as u64;

    // 1. Partition video samples into ~500 ms chunks (recording each chunk's start_us & byte size).
    let mut raw_video: Vec<(u64, usize, usize, u64)> = Vec::new();
    let mut chunk_start = 0usize;
    let mut chunk_count = 0usize;
    let mut chunk_ticks = 0u64;
    let mut chunk_bytes = 0u64;
    let mut acc_ticks = 0u64;
    let mut chunk_start_us = 0u64;

    for i in 0..video.sizes.len() {
        if chunk_count == 0 {
            chunk_start = i;
            chunk_start_us = ((acc_ticks as u128 * 1_000_000) / ts as u128) as u64;
        }
        let d = video.durations[i] as u64;
        chunk_count += 1;
        chunk_ticks += d;
        chunk_bytes += video.sizes[i] as u64;
        acc_ticks += d;

        if chunk_ticks >= target_ticks || i + 1 == video.sizes.len() {
            raw_video.push((chunk_start_us, chunk_start, chunk_count, chunk_bytes));
            chunk_count = 0;
            chunk_ticks = 0;
            chunk_bytes = 0;
        }
    }

    // 2. Partition each audio track into 500 ms chunks (25 × 20 ms Opus packets).
    let mut raw_audio: Vec<Vec<(u64, usize, usize, u64)>> = Vec::with_capacity(active_audio.len());
    for track in active_audio {
        let mut chunks = Vec::new();
        let mut start = 0usize;
        while start < track.packets.len() {
            let count = AUDIO_PACKETS_PER_CHUNK.min(track.packets.len() - start);
            let bytes: u64 = track.packets[start..start + count]
                .iter()
                .map(|p| p.len() as u64)
                .sum();
            let start_us = (start as u64) * 20_000;
            chunks.push((start_us, start, count, bytes));
            start += count;
        }
        raw_audio.push(chunks);
    }

    // 3. Merge-sort chunks by `start_us` (audio before video on ties).
    let mut video_chunks = Vec::with_capacity(raw_video.len());
    let mut audio_chunks: Vec<Vec<TrackChunk>> =
        raw_audio.iter().map(|c| Vec::with_capacity(c.len())).collect();
    let total_items = raw_video.len() + raw_audio.iter().map(Vec::len).sum::<usize>();
    let mut mdat_items = Vec::with_capacity(total_items);
    let mut mdat_len: u64 = 0;

    let mut v_idx = 0usize;
    let mut a_idx = vec![0usize; raw_audio.len()];

    loop {
        // Find the earliest remaining audio chunk across all audio tracks.
        let mut best_audio: Option<(usize, u64)> = None;
        for (t, chunks) in raw_audio.iter().enumerate() {
            if let Some(&(start_us, _, _, _)) = chunks.get(a_idx[t]) {
                if best_audio.is_none_or(|(_, best_us)| start_us < best_us) {
                    best_audio = Some((t, start_us));
                }
            }
        }
        let next_video_us = raw_video.get(v_idx).map(|&(us, _, _, _)| us);

        match (best_audio, next_video_us) {
            (Some((t, a_us)), Some(v_us)) if a_us <= v_us => {
                let (_, start, count, bytes) = raw_audio[t][a_idx[t]];
                a_idx[t] += 1;
                audio_chunks[t].push(TrackChunk { count, mdat_rel: mdat_len });
                mdat_items.push(MdatItem::Audio { track_idx: t, start, count });
                mdat_len += bytes;
            }
            (Some((t, _)), None) => {
                let (_, start, count, bytes) = raw_audio[t][a_idx[t]];
                a_idx[t] += 1;
                audio_chunks[t].push(TrackChunk { count, mdat_rel: mdat_len });
                mdat_items.push(MdatItem::Audio { track_idx: t, start, count });
                mdat_len += bytes;
            }
            (_, Some(_)) => {
                let (_, start, count, bytes) = raw_video[v_idx];
                v_idx += 1;
                video_chunks.push(TrackChunk { count, mdat_rel: mdat_len });
                mdat_items.push(MdatItem::Video { start, count });
                mdat_len += bytes;
            }
            (None, None) => break,
        }
    }

    InterleavePlan {
        video_chunks,
        audio_chunks,
        mdat_items,
        mdat_len,
    }
}

fn write_mp4_with_video_writer(
    dest: &Path,
    video: &VideoTrackMeta,
    audio_tracks: &[OpusAudioTrack],
    mut write_video_range: impl FnMut(usize, usize, &mut io::BufWriter<&mut File>) -> Result<(), String>,
) -> Result<u64, String> {
    if video.sizes.is_empty() {
        return Err("cannot mux MP4 with zero video frames".into());
    }
    let ftyp = build_ftyp(video.entry_tag);
    let active_audio: Vec<&OpusAudioTrack> =
        audio_tracks.iter().filter(|t| !t.packets.is_empty()).collect();

    let plan = plan_interleaved_chunks(video, &active_audio);
    let mdat_len = plan.mdat_len;

    let mdat_header_len: u64 = if mdat_len + 8 <= u32::MAX as u64 { 8 } else { 16 };
    let total_chunks = plan.video_chunks.len()
        + plan.audio_chunks.iter().map(Vec::len).sum::<usize>();
    let moov_est = (video.sizes.len() * 8 + total_chunks * 20 + 1_048_576) as u64;
    let use_co64 = (ftyp.len() as u64) + moov_est + mdat_header_len + mdat_len > u32::MAX as u64;
    let dummy_moov = build_moov(
        video,
        &active_audio,
        0,
        &plan.video_chunks,
        &plan.audio_chunks,
        use_co64,
    );
    let mdat_data_start = ftyp.len() as u64 + dummy_moov.len() as u64 + mdat_header_len;
    let moov = build_moov(
        video,
        &active_audio,
        mdat_data_start,
        &plan.video_chunks,
        &plan.audio_chunks,
        use_co64,
    );
    debug_assert_eq!(moov.len(), dummy_moov.len(), "moov size must not change between offset passes");

    let mut file = File::create(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
    let mut writer = io::BufWriter::with_capacity(256 * 1024, &mut file);
    writer.write_all(&ftyp).map_err(|e| format!("write ftyp: {e}"))?;
    writer.write_all(&moov).map_err(|e| format!("write moov: {e}"))?;

    if mdat_header_len == 8 {
        let total = (mdat_len + 8) as u32;
        writer.write_all(&total.to_be_bytes()).map_err(|e| format!("write mdat size: {e}"))?;
        writer.write_all(b"mdat").map_err(|e| format!("write mdat tag: {e}"))?;
    } else {
        writer.write_all(&1u32.to_be_bytes()).map_err(|e| format!("write mdat ext: {e}"))?;
        writer.write_all(b"mdat").map_err(|e| format!("write mdat tag: {e}"))?;
        let total = mdat_len + 16;
        writer.write_all(&total.to_be_bytes()).map_err(|e| format!("write mdat size64: {e}"))?;
    }

    for item in &plan.mdat_items {
        match *item {
            MdatItem::Video { start, count } => {
                write_video_range(start, count, &mut writer)?;
            }
            MdatItem::Audio { track_idx, start, count } => {
                for pkt in &active_audio[track_idx].packets[start..start + count] {
                    writer.write_all(pkt).map_err(|e| format!("write audio packet: {e}"))?;
                }
            }
        }
    }
    writer.flush().map_err(|e| format!("flush MP4: {e}"))?;
    let total_bytes = ftyp.len() as u64 + moov.len() as u64 + mdat_header_len + mdat_len;
    Ok(total_bytes)
}

/// Compute exact muxed video duration in microseconds from the same 90 kHz cumulative
/// tick schedule (including the trailing frame's `fallback_delta`) used by `write_mp4`.
pub fn compute_video_duration_us(frames: &[VideoInputFrame]) -> u64 {
    let Some(first_key) = frames.iter().position(|f| f.is_keyframe) else {
        return 0;
    };
    let slice = &frames[first_key..];
    if slice.is_empty() {
        return 0;
    }
    let total_ticks: u64 = compute_video_durations_ticks(slice)
        .into_iter()
        .map(u64::from)
        .sum();
    (total_ticks.saturating_mul(1_000_000) + (VIDEO_TIMESCALE as u64) / 2) / (VIDEO_TIMESCALE as u64)
}

/// Compute per-frame durations in 90 kHz ticks cumulatively from absolute `pts_us`
/// (zero cumulative rounding drift over long 120 fps clips, and no 2 s cap that would
/// desync static desktop / 5 fps video from audio).
fn compute_video_durations_ticks(slice: &[VideoInputFrame]) -> Vec<u32> {
    let base_pts = slice[0].pts_us;
    let mut deltas_ticks: Vec<u32> = Vec::with_capacity(slice.len());
    let mut positive_deltas: Vec<u32> = Vec::with_capacity(slice.len());
    let mut emitted_ticks: u64 = 0;

    for i in 0..slice.len().saturating_sub(1) {
        let rel_us = (slice[i + 1].pts_us - base_pts).max(0) as u64;
        let target_ticks = (rel_us.saturating_mul(VIDEO_TIMESCALE as u64) + 500_000) / 1_000_000;
        let ticks = target_ticks
            .saturating_sub(emitted_ticks)
            .max(1)
            .min(u32::MAX as u64) as u32;
        emitted_ticks += ticks as u64;
        deltas_ticks.push(ticks);
        positive_deltas.push(ticks);
    }
    let fallback_delta = if positive_deltas.is_empty() {
        VIDEO_TIMESCALE / 30
    } else {
        positive_deltas.sort_unstable();
        // Cap the trailing frame's synthetic duration to 200 ms so static/idle low-FPS
        // streams don't stretch the MP4 video track seconds past audio and clip metadata.
        positive_deltas[positive_deltas.len() / 2].min(VIDEO_TIMESCALE / 5)
    };
    deltas_ticks.push(fallback_delta);
    deltas_ticks
}

/// Convert raw wire video frames (Annex B / HVCC / OBU) into MP4 samples + codec configuration box.
pub fn format_video_track(
    codec: ClipVideoCodec,
    width: u32,
    height: u32,
    frames: &[VideoInputFrame],
) -> Result<FormattedVideoTrack, String> {
    let first_key = frames
        .iter()
        .position(|f| f.is_keyframe)
        .ok_or_else(|| "clip buffer contains no keyframe".to_string())?;
    let slice = &frames[first_key..];
    if slice.is_empty() {
        return Err("clip buffer contains no frames after keyframe".into());
    }

    let config_payload = extract_codec_config(codec, slice)?;
    let prefer_lp = codec == ClipVideoCodec::Hevc
        && slice
            .iter()
            .any(|f| f.description.as_deref().is_some_and(is_iso_hvcc));
    let deltas_ticks = compute_video_durations_ticks(slice);

    let mut samples = Vec::with_capacity(slice.len());
    for (f, duration) in slice.iter().zip(deltas_ticks) {
        let mut data = Vec::with_capacity(formatted_frame_len(codec, &f.data, prefer_lp));
        write_formatted_frame(codec, &f.data, prefer_lp, &mut data)?;
        samples.push(FormattedVideoSample {
            duration,
            is_keyframe: f.is_keyframe,
            data,
        });
    }

    Ok(FormattedVideoTrack {
        entry_tag: codec.sample_entry_tag(),
        config_tag: codec.config_box_tag(),
        config_payload,
        width: width.clamp(16, u16::MAX as u32) as u16,
        height: height.clamp(16, u16::MAX as u32) as u16,
        timescale: VIDEO_TIMESCALE,
        samples,
    })
}

// ── Codec bitstream formatters ───────────────────────────────────────────────────────────────

/// Split an Annex B byte stream (`00 00 01` or `00 00 00 01`) into NAL unit slices (without start codes).
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;
    let mut nal_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = nal_start {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    nals.push(&data[start..end]);
                }
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nal_start {
        if start < len {
            nals.push(&data[start..len]);
        }
    }
    nals
}

/// Whether `data` begins with an Annex B start code (`00 00 01` or `00 00 00 01`).
fn is_annex_b(data: &[u8]) -> bool {
    (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1)
        || (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
}

/// Split 4-byte big-endian length-prefixed AVCC/HVCC NAL units.
fn split_length_prefixed_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos.checked_add(len).is_none_or(|end| end > data.len()) {
            break;
        }
        nals.push(&data[pos..pos + len]);
        pos += len;
    }
    nals
}

/// Split 4-byte big-endian length-prefixed AVCC/HVCC NAL units, succeeding ONLY if the
/// entire buffer is partitioned cleanly with no trailing bytes, every NAL has >= 2 bytes,
/// and every NAL header satisfies the codec's wire invariants (`forbidden_zero_bit == 0`,
/// non-zero H.264 NAL type / non-zero HEVC `nuh_temporal_id_plus1`).
fn split_length_prefixed_nals_exact(data: &[u8], codec: ClipVideoCodec) -> Option<Vec<&[u8]>> {
    if data.len() < 6 {
        return None;
    }
    let mut nals = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len < 2 || pos.checked_add(len).is_none_or(|end| end > data.len()) {
            return None;
        }
        let nal = &data[pos..pos + len];
        if (nal[0] & 0x80) != 0 {
            return None;
        }
        match codec {
            ClipVideoCodec::H264 => {
                if (nal[0] & 0x1F) == 0 {
                    return None;
                }
            }
            ClipVideoCodec::Hevc => {
                if (nal[1] & 0x07) == 0 {
                    return None;
                }
            }
            ClipVideoCodec::Av1 => return None,
        }
        nals.push(nal);
        pos += len;
    }
    if nals.is_empty() {
        None
    } else {
        Some(nals)
    }
}

/// Split a frame or description buffer into NAL units, auto-detecting Annex B vs 4-byte
/// length-prefixed HVCC/AVCC framing with codec-aware NAL header validation.
fn split_nals_for_codec(data: &[u8], codec: ClipVideoCodec, prefer_length_prefixed: bool) -> Vec<&[u8]> {
    if let Some(lp) = split_length_prefixed_nals_exact(data, codec) {
        return lp;
    }
    if prefer_length_prefixed {
        let lp = split_length_prefixed_nals(data);
        if !lp.is_empty() {
            return lp;
        }
    }
    if is_annex_b(data) {
        split_annex_b_nals(data)
    } else {
        let lp = split_length_prefixed_nals(data);
        if !lp.is_empty() {
            lp
        } else {
            split_annex_b_nals(data)
        }
    }
}

/// Whether `desc` is an already-serialized ISO/IEC 14496-15 `hvcC` configuration record
/// (as emitted by Linux `encoder_linux.rs::build_hevc_hvcc`).
fn is_iso_hvcc(desc: &[u8]) -> bool {
    desc.len() >= 23 && desc[0] == 1 && !is_annex_b(desc)
}

/// Whether `desc` is an already-serialized AV1-ISOBMFF `av1C` configuration record
/// (marker=1, version=1 -> `0x81`, followed by at least 3 header bytes + configOBUs).
fn is_iso_av1c(desc: &[u8]) -> bool {
    desc.len() >= 4 && desc[0] == 0x81
}

/// Minimal MSB-first bit reader for parsing HEVC SPS RBSP `chroma_format_idc`.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((b >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        let next = self.bit_pos.checked_add(n)?;
        if next > self.data.len() * 8 {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some((1u32 << leading_zeros) - 1 + suffix)
    }
}

/// Parse `chroma_format_idc` (`0..=3`: 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4) from an unescaped
/// HEVC SPS RBSP (`nal_header` + `seq_parameter_set_rbsp`, ITU-T H.265 §7.3.2.2.1).
fn parse_hevc_sps_chroma_format(rbsp: &[u8]) -> Option<u8> {
    // Skip 2-byte NAL unit header.
    let mut br = BitReader::new(rbsp.get(2..)?);
    let _vps_id = br.read_bits(4)?;
    let max_sub_layers_minus1 = br.read_bits(3)? as usize;
    let _temporal_id_nesting_flag = br.read_bit()?;
    // profile_tier_level(1, max_sub_layers_minus1):
    // general_profile_space(2) + tier(1) + profile_idc(5) + compat(32) + constraint(48) + level_idc(8) = 96 bits.
    br.skip_bits(96)?;
    let mut sub_profile_present = [false; 8];
    let mut sub_level_present = [false; 8];
    for i in 0..max_sub_layers_minus1.min(8) {
        sub_profile_present[i] = br.read_bit()? != 0;
        sub_level_present[i] = br.read_bit()? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            br.skip_bits(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1.min(8) {
        if sub_profile_present[i] {
            br.skip_bits(88)?;
        }
        if sub_level_present[i] {
            br.skip_bits(8)?;
        }
    }
    let _sps_id = br.read_ue()?;
    let chroma_format_idc = br.read_ue()?;
    (chroma_format_idc <= 3).then_some(chroma_format_idc as u8)
}

fn extract_codec_config(codec: ClipVideoCodec, frames: &[VideoInputFrame]) -> Result<Vec<u8>, String> {
    match codec {
        ClipVideoCodec::H264 => extract_h264_avcc(frames),
        ClipVideoCodec::Hevc => extract_hevc_hvcc(frames),
        ClipVideoCodec::Av1 => extract_av1_av1c(frames),
    }
}

/// Zero-allocation exact length-prefixed validator matching `split_length_prefixed_nals_exact`.
fn is_exact_length_prefixed(data: &[u8], codec: ClipVideoCodec) -> bool {
    if data.len() < 6 {
        return false;
    }
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return false;
        }
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len < 2 || pos.checked_add(len).is_none_or(|end| end > data.len()) {
            return false;
        }
        let nal = &data[pos..pos + len];
        if (nal[0] & 0x80) != 0 {
            return false;
        }
        match codec {
            ClipVideoCodec::H264 => {
                if (nal[0] & 0x1F) == 0 {
                    return false;
                }
            }
            ClipVideoCodec::Hevc => {
                if (nal[1] & 0x07) == 0 {
                    return false;
                }
            }
            ClipVideoCodec::Av1 => return false,
        }
        pos += len;
        count += 1;
    }
    count > 0
}

fn has_any_length_prefixed_nal(data: &[u8]) -> bool {
    if data.len() < 5 {
        return false;
    }
    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    len > 0 && 4usize.checked_add(len).is_some_and(|end| end <= data.len())
}

fn for_each_length_prefixed_nal<'a, E>(
    data: &'a [u8],
    mut f: impl FnMut(&'a [u8]) -> Result<(), E>,
) -> Result<(), E> {
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos.checked_add(len).is_none_or(|end| end > data.len()) {
            break;
        }
        f(&data[pos..pos + len])?;
        pos += len;
    }
    Ok(())
}

fn for_each_annex_b_nal<'a, E>(
    data: &'a [u8],
    mut f: impl FnMut(&'a [u8]) -> Result<(), E>,
) -> Result<(), E> {
    let len = data.len();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;
    while i < len {
        let sc_len = if i + 3 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 <= len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(start) = nal_start {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    f(&data[start..end])?;
                }
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start {
        if start < len {
            f(&data[start..len])?;
        }
    }
    Ok(())
}

/// Zero-allocation codec-aware NAL unit iterator matching `split_nals_for_codec`.
fn for_each_nal_for_codec<'a, E>(
    data: &'a [u8],
    codec: ClipVideoCodec,
    prefer_length_prefixed: bool,
    f: impl FnMut(&'a [u8]) -> Result<(), E>,
) -> Result<(), E> {
    if is_exact_length_prefixed(data, codec) {
        return for_each_length_prefixed_nal(data, f);
    }
    if prefer_length_prefixed && has_any_length_prefixed_nal(data) {
        return for_each_length_prefixed_nal(data, f);
    }
    if is_annex_b(data) {
        for_each_annex_b_nal(data, f)
    } else if has_any_length_prefixed_nal(data) {
        for_each_length_prefixed_nal(data, f)
    } else {
        for_each_annex_b_nal(data, f)
    }
}

/// Zero-allocation AV1 OBU iterator matching `parse_av1_obus`. Returns number of OBUs visited.
fn for_each_av1_obu<'a, E>(
    data: &'a [u8],
    mut f: impl FnMut(u8, &'a [u8], &'a [u8]) -> Result<(), E>,
) -> Result<usize, E> {
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        pos += 1;
        let obu_type = (header >> 3) & 0x0F;
        let has_ext = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        if has_ext {
            if pos >= data.len() {
                break;
            }
            pos += 1;
        }
        let payload_len = if has_size {
            let Some((sz, n)) = read_leb128(&data[pos..]) else {
                break;
            };
            pos += n;
            sz
        } else {
            data.len().saturating_sub(pos)
        };
        let end = pos.saturating_add(payload_len).min(data.len());
        f(obu_type, &data[start..end], &data[pos..end])?;
        count += 1;
        pos = end;
    }
    Ok(count)
}

fn formatted_frame_len(codec: ClipVideoCodec, data: &[u8], prefer_length_prefixed: bool) -> usize {
    match codec {
        ClipVideoCodec::H264 => {
            let mut total = 0usize;
            let _ = for_each_nal_for_codec::<std::convert::Infallible>(
                data,
                codec,
                prefer_length_prefixed,
                |nal| {
                    let nal_type = nal[0] & 0x1F;
                    if !matches!(nal_type, 7 | 8 | 9) {
                        total += 4 + nal.len();
                    }
                    Ok(())
                },
            );
            total
        }
        ClipVideoCodec::Hevc => {
            let mut total = 0usize;
            let _ = for_each_nal_for_codec::<std::convert::Infallible>(
                data,
                codec,
                prefer_length_prefixed,
                |nal| {
                    if nal.len() >= 2 {
                        let nal_type = (nal[0] >> 1) & 0x3F;
                        if !matches!(nal_type, 32 | 33 | 34 | 35) {
                            total += 4 + nal.len();
                        }
                    }
                    Ok(())
                },
            );
            total
        }
        ClipVideoCodec::Av1 => {
            let mut total = 0usize;
            let count = for_each_av1_obu::<std::convert::Infallible>(data, |ty, full, _| {
                if ty != 2 {
                    total += full.len();
                }
                Ok(())
            })
            .unwrap_or(0);
            if count == 0 { data.len() } else { total }
        }
    }
}

fn write_formatted_frame(
    codec: ClipVideoCodec,
    data: &[u8],
    prefer_length_prefixed: bool,
    writer: &mut impl Write,
) -> Result<(), String> {
    match codec {
        ClipVideoCodec::H264 => for_each_nal_for_codec(data, codec, prefer_length_prefixed, |nal| {
            let nal_type = nal[0] & 0x1F;
            if matches!(nal_type, 7 | 8 | 9) {
                return Ok(());
            }
            writer
                .write_all(&(nal.len() as u32).to_be_bytes())
                .map_err(|e| format!("write h264 nal len: {e}"))?;
            writer
                .write_all(nal)
                .map_err(|e| format!("write h264 nal: {e}"))
        }),
        ClipVideoCodec::Hevc => for_each_nal_for_codec(data, codec, prefer_length_prefixed, |nal| {
            if nal.len() < 2 {
                return Ok(());
            }
            let nal_type = (nal[0] >> 1) & 0x3F;
            if matches!(nal_type, 32 | 33 | 34 | 35) {
                return Ok(());
            }
            writer
                .write_all(&(nal.len() as u32).to_be_bytes())
                .map_err(|e| format!("write hevc nal len: {e}"))?;
            writer
                .write_all(nal)
                .map_err(|e| format!("write hevc nal: {e}"))
        }),
        ClipVideoCodec::Av1 => {
            let count = for_each_av1_obu(data, |ty, full, _| -> Result<(), String> {
                if ty != 2 {
                    writer
                        .write_all(full)
                        .map_err(|e| format!("write av1 obu: {e}"))?;
                }
                Ok(())
            })?;
            if count == 0 {
                writer
                    .write_all(data)
                    .map_err(|e| format!("write av1 frame: {e}"))?;
            }
            Ok(())
        }
    }
}

/// Extract a compact parameter-set fingerprint from a keyframe so `StreamBuffer` can detect
/// mid-stream resolution or encoder-reopen parameter-set changes without full parsing.
pub fn keyframe_param_fingerprint(
    codec: ClipVideoCodec,
    data: &[u8],
    description: Option<&[u8]>,
) -> Option<Vec<u8>> {
    match codec {
        ClipVideoCodec::H264 => {
            let mut out = Vec::new();
            if let Some(d) = description {
                for nal in split_nals_for_codec(d, ClipVideoCodec::H264, false) {
                    if matches!(nal[0] & 0x1F, 7 | 8) {
                        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                        out.extend_from_slice(nal);
                    }
                }
            }
            if out.is_empty() {
                for nal in split_nals_for_codec(data, ClipVideoCodec::H264, false) {
                    if matches!(nal[0] & 0x1F, 7 | 8) {
                        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                        out.extend_from_slice(nal);
                    }
                }
            }
            (!out.is_empty()).then_some(out)
        }
        ClipVideoCodec::Hevc => {
            if let Some(d) = description.filter(|d| is_iso_hvcc(d)) {
                return Some(d.to_vec());
            }
            let mut out = Vec::new();
            let scan = |buf: &[u8], dst: &mut Vec<u8>| {
                for nal in split_nals_for_codec(buf, ClipVideoCodec::Hevc, false) {
                    if nal.len() >= 2 && matches!((nal[0] >> 1) & 0x3F, 32 | 33 | 34) {
                        dst.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                        dst.extend_from_slice(nal);
                    }
                }
            };
            if let Some(d) = description {
                scan(d, &mut out);
            }
            if out.is_empty() {
                scan(data, &mut out);
            }
            (!out.is_empty()).then_some(out)
        }
        ClipVideoCodec::Av1 => {
            if let Some(d) = description.filter(|d| is_iso_av1c(d)) {
                return Some(d.to_vec());
            }
            for (ty, full, _) in parse_av1_obus(data) {
                if ty == 1 {
                    return Some(full.to_vec());
                }
            }
            None
        }
    }
}

fn extract_h264_avcc(frames: &[VideoInputFrame]) -> Result<Vec<u8>, String> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    // Scan description + keyframes for SPS (7) and PPS (8).
    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            for nal in split_nals_for_codec(desc, ClipVideoCodec::H264, false) {
                match nal[0] & 0x1F {
                    7 if sps.is_none() => sps = Some(nal.to_vec()),
                    8 if pps.is_none() => pps = Some(nal.to_vec()),
                    _ => {}
                }
            }
        }
        for nal in split_nals_for_codec(&frame.data, ClipVideoCodec::H264, false) {
            match nal[0] & 0x1F {
                7 if sps.is_none() => sps = Some(nal.to_vec()),
                8 if pps.is_none() => pps = Some(nal.to_vec()),
                _ => {}
            }
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }

    let sps = sps.ok_or_else(|| "H.264 clip missing SPS NAL unit".to_string())?;
    let pps = pps.ok_or_else(|| "H.264 clip missing PPS NAL unit".to_string())?;
    if sps.len() < 4 {
        return Err("H.264 SPS NAL unit too short".into());
    }
    if sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return Err("H.264 SPS/PPS NAL unit exceeds 65535-byte avcC limit".into());
    }

    // Build avcC box payload (ISO/IEC 14496-15 §5.2.4.1).
    let mut avcc = Vec::with_capacity(16 + sps.len() + pps.len());
    avcc.push(1); // configurationVersion
    avcc.push(sps[1]); // AVCProfileIndication
    avcc.push(sps[2]); // profile_compatibility
    avcc.push(sps[3]); // AVCLevelIndication
    avcc.push(0xFF); // 6 reserved 1-bits + lengthSizeMinusOne = 3 (4-byte NAL length)
    avcc.push(0xE1); // 3 reserved 1-bits + numOfSequenceParameterSets = 1
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1); // numOfPictureParameterSets = 1
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);
    if matches!(sps[1], 100 | 110 | 122 | 144 | 244) {
        // High profile extension (ISO/IEC 14496-15 §5.2.4.1.1):
        // chroma_format: 1 = 4:2:0, 2 = 4:2:2, 3 = 4:4:4; 8-bit luma/chroma, 0 SPS-ext.
        let chroma_byte: u8 = match sps[1] {
            144 | 244 => 0xFF, // 4:4:4
            122 => 0xFE,       // 4:2:2
            _ => 0xFD,         // 4:2:0
        };
        avcc.extend_from_slice(&[chroma_byte, 0xF8, 0xF8, 0x00]);
    }
    Ok(avcc)
}

/// Remove H.264/HEVC emulation prevention bytes (`00 00 03` → `00 00`) from a NAL payload.
fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn extract_hevc_hvcc(frames: &[VideoInputFrame]) -> Result<Vec<u8>, String> {
    // Fast path: Linux HEVC streams already ship a valid ISO `hvcC` configuration record
    // in `frame.description` — reuse it verbatim!
    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = frame.description.as_deref() {
            if is_iso_hvcc(desc) {
                return Ok(desc.to_vec());
            }
        }
    }

    let mut vps: Option<Vec<u8>> = None;
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            for nal in split_nals_for_codec(desc, ClipVideoCodec::Hevc, false) {
                if nal.len() < 2 {
                    continue;
                }
                match (nal[0] >> 1) & 0x3F {
                    32 if vps.is_none() => vps = Some(nal.to_vec()),
                    33 if sps.is_none() => sps = Some(nal.to_vec()),
                    34 if pps.is_none() => pps = Some(nal.to_vec()),
                    _ => {}
                }
            }
        }
        for nal in split_nals_for_codec(&frame.data, ClipVideoCodec::Hevc, false) {
            if nal.len() < 2 {
                continue;
            }
            match (nal[0] >> 1) & 0x3F {
                32 if vps.is_none() => vps = Some(nal.to_vec()),
                33 if sps.is_none() => sps = Some(nal.to_vec()),
                34 if pps.is_none() => pps = Some(nal.to_vec()),
                _ => {}
            }
        }
        if vps.is_some() && sps.is_some() && pps.is_some() {
            break;
        }
    }

    let sps = sps.ok_or_else(|| "HEVC clip missing SPS NAL unit".to_string())?;
    let pps = pps.ok_or_else(|| "HEVC clip missing PPS NAL unit".to_string())?;
    if sps.len() > u16::MAX as usize
        || pps.len() > u16::MAX as usize
        || vps.as_ref().is_some_and(|v| v.len() > u16::MAX as usize)
    {
        return Err("HEVC VPS/SPS/PPS NAL unit exceeds 65535-byte hvcC limit".into());
    }

    let rbsp = unescape_rbsp(&sps);
    let (ptl_0, compat, constraint, level_idc, num_temporal_layers, temporal_nested) = if rbsp.len() >= 15 {
        let max_sub_minus1 = (rbsp[2] >> 1) & 0x07;
        let nested = rbsp[2] & 0x01;
        let mut c4 = [0u8; 4];
        c4.copy_from_slice(&rbsp[4..8]);
        let mut c6 = [0u8; 6];
        c6.copy_from_slice(&rbsp[8..14]);
        (rbsp[3], c4, c6, rbsp[14], max_sub_minus1 + 1, nested)
    } else {
        (1, [0x60, 0, 0, 0], [0x90, 0, 0, 0, 0, 0], 153, 1, 1)
    };

    // Parse exact chroma_format_idc from SPS RBSP (falling back to profile_idc heuristic only if truncated).
    let chroma_format: u8 = parse_hevc_sps_chroma_format(&rbsp)
        .unwrap_or_else(|| if (ptl_0 & 0x1F) == 4 { 3 } else { 1 });

    // Build hvcC box payload (ISO/IEC 14496-15 §8.3.3.1).
    let mut hvcc = Vec::with_capacity(64 + sps.len() + pps.len());
    hvcc.push(1); // configurationVersion
    hvcc.push(ptl_0);
    hvcc.extend_from_slice(&compat);
    hvcc.extend_from_slice(&constraint);
    hvcc.push(level_idc);
    hvcc.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    hvcc.push(0xFC); // parallelismType = 0
    hvcc.push(0xFC | (chroma_format & 0x03));
    hvcc.push(0xF8); // bitDepthLumaMinus8 = 0
    hvcc.push(0xF8); // bitDepthChromaMinus8 = 0
    hvcc.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
    let misc = ((num_temporal_layers & 0x07) << 3) | ((temporal_nested & 0x01) << 2) | 3; // lengthSizeMinusOne = 3
    hvcc.push(misc);

    let array_count = if vps.is_some() { 3u8 } else { 2u8 };
    hvcc.push(array_count);
    let push_array = |out: &mut Vec<u8>, nal_type: u8, bytes: &[u8]| {
        out.push(0x80 | (nal_type & 0x3F)); // array_completeness = 1
        out.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(bytes);
    };
    if let Some(vps) = &vps {
        push_array(&mut hvcc, 32, vps);
    }
    push_array(&mut hvcc, 33, &sps);
    push_array(&mut hvcc, 34, &pps);
    Ok(hvcc)
}

/// Read an unsigned LEB128 integer from `data[pos..]`, returning `(value, bytes_read)`.
fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value: u64 = 0;
    for (i, &b) in data.iter().take(8).enumerate() {
        value |= ((b & 0x7F) as u64) << (i * 7);
        if (b & 0x80) == 0 {
            let v = usize::try_from(value).ok()?;
            return Some((v, i + 1));
        }
    }
    None
}

/// Iterate OBUs in a size-delimited AV1 temporal unit, yielding `(obu_type, full_obu_slice, payload_slice)`.
fn parse_av1_obus(data: &[u8]) -> Vec<(u8, &[u8], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        pos += 1;
        let obu_type = (header >> 3) & 0x0F;
        let has_ext = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        if has_ext {
            if pos >= data.len() {
                break;
            }
            pos += 1;
        }
        let payload_len = if has_size {
            let Some((sz, n)) = read_leb128(&data[pos..]) else {
                break;
            };
            pos += n;
            sz
        } else {
            data.len().saturating_sub(pos)
        };
        let end = pos.saturating_add(payload_len).min(data.len());
        out.push((obu_type, &data[start..end], &data[pos..end]));
        pos = end;
    }
    out
}

fn extract_av1_av1c(frames: &[VideoInputFrame]) -> Result<Vec<u8>, String> {
    // Fast path: Linux NVENC AV1 ships a valid `av1C` box payload (`0x81 ...` + configOBUs)
    // in `frame.description` — reuse it verbatim if it contains a Sequence Header OBU.
    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = frame.description.as_deref() {
            if is_iso_av1c(desc)
                && parse_av1_obus(&desc[4..])
                    .iter()
                    .any(|(ty, _, payload)| *ty == 1 && !payload.is_empty())
            {
                return Ok(desc.to_vec());
            }
        }
    }

    let mut seq_obu: Option<(Vec<u8>, Vec<u8>)> = None;

    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            let scan_slice = if is_iso_av1c(desc) { &desc[4..] } else { desc.as_ref() };
            for (ty, full, payload) in parse_av1_obus(scan_slice) {
                if ty == 1 && !payload.is_empty() {
                    seq_obu = Some((full.to_vec(), payload.to_vec()));
                    break;
                }
            }
        }
        if seq_obu.is_none() {
            for (ty, full, payload) in parse_av1_obus(&frame.data) {
                if ty == 1 && !payload.is_empty() {
                    seq_obu = Some((full.to_vec(), payload.to_vec()));
                    break;
                }
            }
        }
        if seq_obu.is_some() {
            break;
        }
    }

    let (seq_full, seq_payload) = seq_obu.ok_or_else(|| "AV1 clip missing Sequence Header OBU".to_string())?;
    let seq_profile = (seq_payload[0] >> 5) & 0x07;
    // Build av1C (AV1-ISOBMFF §2.3.3): 4-byte header + Sequence Header OBU.
    let seq_level_idx_0: u8 = 13;
    let subsampling_byte: u8 = if seq_profile == 1 { 0x00 } else { 0x0C };
    let mut av1c = Vec::with_capacity(4 + seq_full.len());
    av1c.push(0x81); // marker=1, version=1
    av1c.push((seq_profile << 5) | (seq_level_idx_0 & 0x1F));
    av1c.push(subsampling_byte); // tier=0, high_bitdepth=0, twelve_bit=0, mono=0, sub_x/sub_y, pos=0
    av1c.push(0x00); // reserved + initial_presentation_delay_present=0
    av1c.extend_from_slice(&seq_full);
    Ok(av1c)
}

// ── ISO BMFF box writers ─────────────────────────────────────────────────────────────────────

fn push_box(out: &mut Vec<u8>, tag: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(tag);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn push_full_box(out: &mut Vec<u8>, tag: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    push_box(out, tag, |b| {
        b.push(version);
        b.push(((flags >> 16) & 0xFF) as u8);
        b.push(((flags >> 8) & 0xFF) as u8);
        b.push((flags & 0xFF) as u8);
        body(b);
    });
}

fn build_ftyp(video_tag: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    push_box(&mut out, b"ftyp", |b| {
        b.extend_from_slice(b"isom");
        b.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        b.extend_from_slice(b"isom");
        b.extend_from_slice(b"iso2");
        b.extend_from_slice(&video_tag);
        b.extend_from_slice(b"mp41");
    });
    out
}

fn build_moov(
    video: &VideoTrackMeta,
    audio_tracks: &[&OpusAudioTrack],
    mdat_data_start: u64,
    video_chunks: &[TrackChunk],
    audio_chunks: &[Vec<TrackChunk>],
    use_co64: bool,
) -> Vec<u8> {
    let video_dur_ticks: u64 = video.durations.iter().map(|&d| d as u64).sum();
    let movie_timescale: u32 = 1000; // ms
    let video_dur_ms = ((video_dur_ticks as u128 * movie_timescale as u128)
        / video.timescale.max(1) as u128)
        .min(u64::MAX as u128) as u64;
    let audio_max_ms = audio_tracks
        .iter()
        .map(|t| {
            let total_samples = t.packets.len() as u64 * OPUS_FRAME_SAMPLES as u64;
            let playable = total_samples.saturating_sub(OPUS_PRE_SKIP as u64);
            ((playable as u128 * movie_timescale as u128) / AUDIO_TIMESCALE as u128)
                .min(u64::MAX as u128) as u64
        })
        .max()
        .unwrap_or(0);
    let movie_dur_ms = video_dur_ms.max(audio_max_ms).max(1);
    let next_track_id = (2 + audio_tracks.len()) as u32;

    let mut out = Vec::with_capacity(4096);
    push_box(&mut out, b"moov", |b| {
        // mvhd (version 1 for 64-bit durations)
        push_full_box(b, b"mvhd", 1, 0, |m| {
            m.extend_from_slice(&0u64.to_be_bytes()); // creation_time
            m.extend_from_slice(&0u64.to_be_bytes()); // modification_time
            m.extend_from_slice(&movie_timescale.to_be_bytes());
            m.extend_from_slice(&movie_dur_ms.to_be_bytes());
            m.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
            m.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
            m.extend_from_slice(&[0u8; 10]); // reserved
            // Unity matrix (36 bytes)
            for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                m.extend_from_slice(&v.to_be_bytes());
            }
            m.extend_from_slice(&[0u8; 24]); // pre_defined
            m.extend_from_slice(&next_track_id.to_be_bytes());
        });

        // Video track (track_id = 1)
        build_video_trak(
            b,
            1,
            video,
            video_dur_ticks,
            video_dur_ms.max(1),
            mdat_data_start,
            video_chunks,
            use_co64,
        );

        // Audio tracks (track_id = 2..)
        // Set alternate_group = 1 on every audio track so players treat them as selectable
        // tracks (playing Track 1 by default rather than summing Track 1+2+3 on top of each other).
        for (idx, (track, chunks)) in audio_tracks.iter().zip(audio_chunks.iter()).enumerate() {
            let track_id = (2 + idx) as u32;
            let enabled = idx == 0;
            build_audio_trak(
                b,
                track_id,
                track,
                movie_timescale,
                mdat_data_start,
                chunks,
                use_co64,
                enabled,
            );
        }
    });
    out
}

fn build_video_trak(
    out: &mut Vec<u8>,
    track_id: u32,
    video: &VideoTrackMeta,
    dur_ticks: u64,
    dur_ms: u64,
    mdat_data_start: u64,
    chunks: &[TrackChunk],
    use_co64: bool,
) {
    push_box(out, b"trak", |t| {
        // tkhd (flags=3: track_enabled | track_in_movie)
        push_full_box(t, b"tkhd", 1, 0x000003, |tk| {
            tk.extend_from_slice(&0u64.to_be_bytes());
            tk.extend_from_slice(&0u64.to_be_bytes());
            tk.extend_from_slice(&track_id.to_be_bytes());
            tk.extend_from_slice(&0u32.to_be_bytes());
            tk.extend_from_slice(&dur_ms.to_be_bytes());
            tk.extend_from_slice(&[0u8; 8]);
            tk.extend_from_slice(&0u16.to_be_bytes()); // layer
            tk.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
            tk.extend_from_slice(&0u16.to_be_bytes()); // volume (0 for video)
            tk.extend_from_slice(&0u16.to_be_bytes());
            for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                tk.extend_from_slice(&v.to_be_bytes());
            }
            tk.extend_from_slice(&((video.width as u32) << 16).to_be_bytes());
            tk.extend_from_slice(&((video.height as u32) << 16).to_be_bytes());
        });

        push_box(t, b"mdia", |md| {
            push_full_box(md, b"mdhd", 1, 0, |mh| {
                mh.extend_from_slice(&0u64.to_be_bytes());
                mh.extend_from_slice(&0u64.to_be_bytes());
                mh.extend_from_slice(&video.timescale.to_be_bytes());
                mh.extend_from_slice(&dur_ticks.to_be_bytes());
                mh.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
                mh.extend_from_slice(&0u16.to_be_bytes());
            });
            push_full_box(md, b"hdlr", 0, 0, |hd| {
                hd.extend_from_slice(&0u32.to_be_bytes());
                hd.extend_from_slice(b"vide");
                hd.extend_from_slice(&[0u8; 12]);
                hd.extend_from_slice(b"VideoHandler\0");
            });
            push_box(md, b"minf", |mi| {
                push_full_box(mi, b"vmhd", 0, 1, |vm| {
                    vm.extend_from_slice(&[0u8; 8]);
                });
                push_dinf(mi);
                push_box(mi, b"stbl", |st| {
                    // stsd
                    push_full_box(st, b"stsd", 0, 0, |sd| {
                        sd.extend_from_slice(&1u32.to_be_bytes());
                        push_box(sd, &video.entry_tag, |ve| {
                            ve.extend_from_slice(&[0u8; 6]);
                            ve.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
                            ve.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
                            ve.extend_from_slice(&video.width.to_be_bytes());
                            ve.extend_from_slice(&video.height.to_be_bytes());
                            ve.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
                            ve.extend_from_slice(&0x0048_0000u32.to_be_bytes());
                            ve.extend_from_slice(&0u32.to_be_bytes());
                            ve.extend_from_slice(&1u16.to_be_bytes()); // frame_count
                            ve.extend_from_slice(&[0u8; 32]); // compressorname
                            ve.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24
                            ve.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
                            push_box(ve, &video.config_tag, |cfg| {
                                cfg.extend_from_slice(&video.config_payload);
                            });
                        });
                    });

                    // stts (run-length encoded frame durations)
                    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
                    for &dur in &video.durations {
                        if let Some(last) = stts_runs.last_mut().filter(|(_, d)| *d == dur) {
                            last.0 += 1;
                        } else {
                            stts_runs.push((1, dur));
                        }
                    }
                    push_full_box(st, b"stts", 0, 0, |ts| {
                        ts.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
                        for (count, delta) in stts_runs {
                            ts.extend_from_slice(&count.to_be_bytes());
                            ts.extend_from_slice(&delta.to_be_bytes());
                        }
                    });

                    // stss (1-based keyframe sample indices)
                    let keyframes: Vec<u32> = video
                        .is_key
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &k)| k.then_some((i + 1) as u32))
                        .collect();
                    if !keyframes.is_empty() {
                        push_full_box(st, b"stss", 0, 0, |ss| {
                            ss.extend_from_slice(&(keyframes.len() as u32).to_be_bytes());
                            for idx in keyframes {
                                ss.extend_from_slice(&idx.to_be_bytes());
                            }
                        });
                    }

                    // stsc (interleaved chunks)
                    push_stsc(st, chunks);

                    // stsz
                    push_full_box(st, b"stsz", 0, 0, |sz| {
                        sz.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
                        sz.extend_from_slice(&(video.sizes.len() as u32).to_be_bytes());
                        for &s in &video.sizes {
                            sz.extend_from_slice(&s.to_be_bytes());
                        }
                    });

                    // stco / co64
                    push_chunk_offsets(st, chunks, mdat_data_start, use_co64);
                });
            });
        });
    });
}

fn build_audio_trak(
    out: &mut Vec<u8>,
    track_id: u32,
    track: &OpusAudioTrack,
    movie_timescale: u32,
    mdat_data_start: u64,
    chunks: &[TrackChunk],
    use_co64: bool,
    enabled_by_default: bool,
) {
    let total_samples = track.packets.len() as u64 * OPUS_FRAME_SAMPLES as u64;
    let playable_samples = total_samples.saturating_sub(OPUS_PRE_SKIP as u64);
    let dur_ms = ((playable_samples * movie_timescale as u64) / AUDIO_TIMESCALE as u64).max(1);
    let flags: u32 = if enabled_by_default { 0x000003 } else { 0x000002 };

    push_box(out, b"trak", |t| {
        push_full_box(t, b"tkhd", 1, flags, |tk| {
            tk.extend_from_slice(&0u64.to_be_bytes());
            tk.extend_from_slice(&0u64.to_be_bytes());
            tk.extend_from_slice(&track_id.to_be_bytes());
            tk.extend_from_slice(&0u32.to_be_bytes());
            tk.extend_from_slice(&dur_ms.to_be_bytes());
            tk.extend_from_slice(&[0u8; 8]);
            tk.extend_from_slice(&0u16.to_be_bytes()); // layer
            tk.extend_from_slice(&1u16.to_be_bytes()); // alternate_group = 1 (audio tracks)
            tk.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
            tk.extend_from_slice(&0u16.to_be_bytes());
            for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                tk.extend_from_slice(&v.to_be_bytes());
            }
            tk.extend_from_slice(&0u32.to_be_bytes()); // width
            tk.extend_from_slice(&0u32.to_be_bytes()); // height
        });

        // edts / elst to skip Opus pre-skip (312 samples = 6.5 ms) for exact A/V sync.
        push_box(t, b"edts", |ed| {
            push_full_box(ed, b"elst", 1, 0, |el| {
                el.extend_from_slice(&1u32.to_be_bytes());
                el.extend_from_slice(&dur_ms.to_be_bytes()); // segment_duration (movie timescale)
                el.extend_from_slice(&(OPUS_PRE_SKIP as i64).to_be_bytes()); // media_time (media timescale)
                el.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer
                el.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction
            });
        });

        push_box(t, b"mdia", |md| {
            push_full_box(md, b"mdhd", 1, 0, |mh| {
                mh.extend_from_slice(&0u64.to_be_bytes());
                mh.extend_from_slice(&0u64.to_be_bytes());
                mh.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
                mh.extend_from_slice(&total_samples.to_be_bytes());
                mh.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
                mh.extend_from_slice(&0u16.to_be_bytes());
            });
            push_full_box(md, b"hdlr", 0, 0, |hd| {
                hd.extend_from_slice(&0u32.to_be_bytes());
                hd.extend_from_slice(b"soun");
                hd.extend_from_slice(&[0u8; 12]);
                hd.extend_from_slice(track.name.as_bytes());
                hd.push(0);
            });
            push_box(md, b"minf", |mi| {
                push_full_box(mi, b"smhd", 0, 0, |sm| {
                    sm.extend_from_slice(&0u32.to_be_bytes());
                });
                push_dinf(mi);
                push_box(mi, b"stbl", |st| {
                    // stsd -> Opus + dOps (Encapsulation of Opus in ISO Base Media File Format)
                    push_full_box(st, b"stsd", 0, 0, |sd| {
                        sd.extend_from_slice(&1u32.to_be_bytes());
                        push_box(sd, b"Opus", |op| {
                            op.extend_from_slice(&[0u8; 6]);
                            op.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
                            op.extend_from_slice(&[0u8; 8]); // reserved
                            op.extend_from_slice(&2u16.to_be_bytes()); // channelcount = 2
                            op.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16
                            op.extend_from_slice(&0u32.to_be_bytes()); // pre_defined + reserved
                            op.extend_from_slice(&(AUDIO_TIMESCALE << 16).to_be_bytes());
                            push_box(op, b"dOps", |dops| {
                                dops.push(0); // Version = 0
                                dops.push(2); // OutputChannelCount = 2 (stereo)
                                dops.extend_from_slice(&OPUS_PRE_SKIP.to_be_bytes());
                                dops.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
                                dops.extend_from_slice(&0i16.to_be_bytes()); // OutputGain = 0
                                dops.push(0); // ChannelMappingFamily = 0
                            });
                        });
                    });

                    // stts (every Opus packet is 960 samples = 20 ms)
                    push_full_box(st, b"stts", 0, 0, |ts| {
                        ts.extend_from_slice(&1u32.to_be_bytes());
                        ts.extend_from_slice(&(track.packets.len() as u32).to_be_bytes());
                        ts.extend_from_slice(&OPUS_FRAME_SAMPLES.to_be_bytes());
                    });

                    // stsc (interleaved chunks)
                    push_stsc(st, chunks);

                    // stsz
                    push_full_box(st, b"stsz", 0, 0, |sz| {
                        sz.extend_from_slice(&0u32.to_be_bytes());
                        sz.extend_from_slice(&(track.packets.len() as u32).to_be_bytes());
                        for pkt in &track.packets {
                            sz.extend_from_slice(&(pkt.len() as u32).to_be_bytes());
                        }
                    });

                    push_chunk_offsets(st, chunks, mdat_data_start, use_co64);
                });
            });
        });
    });
}

fn push_dinf(out: &mut Vec<u8>) {
    push_box(out, b"dinf", |di| {
        push_full_box(di, b"dref", 0, 0, |dr| {
            dr.extend_from_slice(&1u32.to_be_bytes());
            push_full_box(dr, b"url ", 0, 1, |_| {});
        });
    });
}

fn push_stsc(out: &mut Vec<u8>, chunks: &[TrackChunk]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let spc = chunk.count as u32;
        if runs.last().is_none_or(|&(_, last_spc)| last_spc != spc) {
            runs.push(((idx + 1) as u32, spc));
        }
    }
    push_full_box(out, b"stsc", 0, 0, |sc| {
        sc.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (first_chunk, spc) in runs {
            sc.extend_from_slice(&first_chunk.to_be_bytes());
            sc.extend_from_slice(&spc.to_be_bytes());
            sc.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
        }
    });
}

fn push_chunk_offsets(out: &mut Vec<u8>, chunks: &[TrackChunk], mdat_data_start: u64, use_co64: bool) {
    if use_co64 {
        push_full_box(out, b"co64", 0, 0, |co| {
            co.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
            for c in chunks {
                co.extend_from_slice(&(mdat_data_start + c.mdat_rel).to_be_bytes());
            }
        });
    } else {
        push_full_box(out, b"stco", 0, 0, |co| {
            co.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
            for c in chunks {
                co.extend_from_slice(&((mdat_data_start + c.mdat_rel) as u32).to_be_bytes());
            }
        });
    }
}

// ── Lossless MP4 video slice reader (for trimming saved clips on disk) ───────────────────────

fn read_be_u16(b: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(0..2)?.try_into().ok()?))
}
fn read_be_u32(b: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(0..4)?.try_into().ok()?))
}
fn read_be_u64(b: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(0..8)?.try_into().ok()?))
}

struct BoxSlice<'a> {
    tag: [u8; 4],
    payload: &'a [u8],
}

fn iter_boxes(mut data: &[u8]) -> Vec<BoxSlice<'_>> {
    let mut boxes = Vec::new();
    while data.len() >= 8 {
        let size32 = read_be_u32(&data[0..4]).unwrap_or(0) as usize;
        let tag: [u8; 4] = data[4..8].try_into().unwrap();
        let (hdr, total) = if size32 == 1 {
            if data.len() < 16 {
                break;
            }
            let size64 = read_be_u64(&data[8..16]).unwrap_or(0) as usize;
            (16, size64)
        } else if size32 == 0 {
            (8, data.len())
        } else {
            (8, size32)
        };
        if total < hdr || total > data.len() {
            break;
        }
        boxes.push(BoxSlice { tag, payload: &data[hdr..total] });
        data = &data[total..];
    }
    boxes
}

fn find_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    iter_boxes(data).into_iter().find(|b| &b.tag == target).map(|b| b.payload)
}

/// Read the `moov` box from a file (handles both faststart and moov-at-end MP4s).
fn read_moov_bytes(file: &mut File) -> Result<Vec<u8>, String> {
    let file_len = file.metadata().map_err(|e| format!("stat MP4: {e}"))?.len();
    let mut pos: u64 = 0;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos)).map_err(|e| format!("seek MP4: {e}"))?;
        file.read_exact(&mut hdr[..8]).map_err(|e| format!("read box hdr: {e}"))?;
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap()) as u64;
        let tag: [u8; 4] = hdr[4..8].try_into().unwrap();
        let (hdr_len, total) = if size32 == 1 {
            file.read_exact(&mut hdr[8..16]).map_err(|e| format!("read box size64: {e}"))?;
            (16u64, u64::from_be_bytes(hdr[8..16].try_into().unwrap()))
        } else if size32 == 0 {
            (8u64, file_len - pos)
        } else {
            (8u64, size32)
        };
        let Some(next_pos) = pos.checked_add(total) else {
            return Err("corrupt MP4 top-level box".into());
        };
        if total < hdr_len || next_pos > file_len {
            return Err("corrupt MP4 top-level box".into());
        }
        if &tag == b"moov" {
            let payload_len = (total - hdr_len) as usize;
            if payload_len > 64 * 1024 * 1024 {
                return Err("MP4 moov box too large".into());
            }
            let mut buf = vec![0u8; payload_len];
            file.read_exact(&mut buf).map_err(|e| format!("read moov: {e}"))?;
            return Ok(buf);
        }
        pos = next_pos;
    }
    Err("MP4 has no moov box".into())
}

/// Read only the sample-table metadata for a GOP-aligned trimmed video slice `[start_us, end_us]`
/// from a saved MP4 on disk (0 video payload bytes loaded into RAM).
pub fn read_video_slice_meta(path: &Path, start_us: u64, end_us: u64) -> Result<TrimmedVideoMeta, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("stat MP4: {e}"))?
        .len();
    let moov = read_moov_bytes(&mut file)?;

    for trak in iter_boxes(&moov).into_iter().filter(|b| &b.tag == b"trak") {
        let Some(mdia) = find_box(trak.payload, b"mdia") else { continue };
        let Some(hdlr) = find_box(mdia, b"hdlr") else { continue };
        if hdlr.len() < 12 || &hdlr[8..12] != b"vide" {
            continue;
        }
        let Some(mdhd) = find_box(mdia, b"mdhd") else { continue };
        let timescale = if mdhd.first() == Some(&1) {
            read_be_u32(mdhd.get(20..24).unwrap_or(&[])).unwrap_or(VIDEO_TIMESCALE)
        } else {
            read_be_u32(mdhd.get(12..16).unwrap_or(&[])).unwrap_or(VIDEO_TIMESCALE)
        }
        .max(1);

        let Some(minf) = find_box(mdia, b"minf") else { continue };
        let Some(stbl) = find_box(minf, b"stbl") else { continue };

        // Parse stsd -> visual sample entry + codec config box.
        let stsd = find_box(stbl, b"stsd").ok_or("missing stsd")?;
        let entries = stsd.get(8..).ok_or("short stsd")?;
        let entry_box = iter_boxes(entries).into_iter().next().ok_or("empty stsd")?;
        if entry_box.payload.len() < 78 {
            return Err("short video sample entry".into());
        }
        let width = read_be_u16(&entry_box.payload[24..26]).unwrap_or(1920);
        let height = read_be_u16(&entry_box.payload[26..28]).unwrap_or(1080);
        let child_boxes = iter_boxes(&entry_box.payload[78..]);
        let cfg_box = child_boxes
            .into_iter()
            .find(|b| matches!(&b.tag, b"avcC" | b"hvcC" | b"av1C"))
            .ok_or("missing video codec config box")?;

        // Parse stsz (sample sizes) with bounded capacity checks against box size.
        const MAX_VIDEO_SAMPLES: usize = 2_000_000;
        let stsz = find_box(stbl, b"stsz").ok_or("missing stsz")?;
        if stsz.len() < 12 {
            return Err("short stsz".into());
        }
        let uniform_size = read_be_u32(&stsz[4..8]).unwrap_or(0);
        let sample_count = read_be_u32(&stsz[8..12]).unwrap_or(0) as usize;
        if sample_count == 0 {
            return Err("video track has 0 samples".into());
        }
        if sample_count > MAX_VIDEO_SAMPLES {
            return Err("video sample count exceeds limit".into());
        }
        let mut sizes = if uniform_size != 0 {
            vec![uniform_size; sample_count]
        } else {
            let avail_entries = (stsz.len() - 12) / 4;
            if sample_count > avail_entries {
                return Err("short stsz table".into());
            }
            let mut v = Vec::with_capacity(sample_count);
            for i in 0..sample_count {
                let off = 12 + i * 4;
                v.push(read_be_u32(&stsz[off..off + 4]).unwrap());
            }
            v
        };
        let _ = &mut sizes;

        // Parse stts (sample durations -> timestamps).
        let stts = find_box(stbl, b"stts").ok_or("missing stts")?;
        let stts_count = read_be_u32(stts.get(4..8).ok_or("short stts")?).unwrap() as usize;
        if stts_count > stts.len().saturating_sub(8) / 8 {
            return Err("short stts table".into());
        }
        let mut durations = Vec::with_capacity(sample_count);
        for i in 0..stts_count {
            let off = 8 + i * 8;
            let count = read_be_u32(&stts[off..off + 4]).unwrap() as usize;
            let delta = read_be_u32(&stts[off + 4..off + 8]).unwrap();
            let take = count.min(sample_count.saturating_sub(durations.len()));
            durations.resize(durations.len() + take, delta);
            if durations.len() >= sample_count {
                break;
            }
        }
        while durations.len() < sample_count {
            durations.push(*durations.last().unwrap_or(&(timescale / 30)));
        }

        // Parse stss (1-based keyframe indices).
        let mut is_key = vec![false; sample_count];
        if let Some(stss) = find_box(stbl, b"stss") {
            let kcount = (read_be_u32(stss.get(4..8).unwrap_or(&[])).unwrap_or(0) as usize)
                .min(stss.len().saturating_sub(8) / 4);
            for i in 0..kcount {
                let off = 8 + i * 4;
                if let Some(idx1) = stss.get(off..off + 4).and_then(read_be_u32) {
                    if let Some(slot) = idx1.checked_sub(1).and_then(|z| is_key.get_mut(z as usize)) {
                        *slot = true;
                    }
                }
            }
        } else {
            is_key.fill(true);
        }

        // Parse stco / co64 + stsc to compute each sample's file byte offset.
        let chunk_offsets: Vec<u64> = if let Some(stco) = find_box(stbl, b"stco") {
            let count = read_be_u32(stco.get(4..8).ok_or("short stco")?).unwrap() as usize;
            if count > stco.len().saturating_sub(8) / 4 {
                return Err("short stco table".into());
            }
            let mut offsets = Vec::with_capacity(count);
            for i in 0..count {
                let off = 8 + i * 4;
                offsets.push(read_be_u32(&stco[off..off + 4]).unwrap() as u64);
            }
            offsets
        } else if let Some(co64) = find_box(stbl, b"co64") {
            let count = read_be_u32(co64.get(4..8).ok_or("short co64")?).unwrap() as usize;
            if count > co64.len().saturating_sub(8) / 8 {
                return Err("short co64 table".into());
            }
            let mut offsets = Vec::with_capacity(count);
            for i in 0..count {
                let off = 8 + i * 8;
                offsets.push(read_be_u64(&co64[off..off + 8]).unwrap());
            }
            offsets
        } else {
            return Err("missing stco/co64".into());
        };

        let stsc = find_box(stbl, b"stsc").ok_or("missing stsc")?;
        let stsc_count = read_be_u32(stsc.get(4..8).ok_or("short stsc")?).unwrap() as usize;
        if stsc_count > stsc.len().saturating_sub(8) / 12 {
            return Err("short stsc table".into());
        }
        let mut stsc_entries = Vec::with_capacity(stsc_count);
        for i in 0..stsc_count {
            let off = 8 + i * 12;
            let first_chunk = read_be_u32(&stsc[off..off + 4]).unwrap() as usize;
            let spc = read_be_u32(&stsc[off + 4..off + 8]).unwrap() as usize;
            stsc_entries.push((first_chunk, spc));
        }

        let mut sample_offsets = Vec::with_capacity(sample_count);
        for (chunk_idx, &chunk_base) in chunk_offsets.iter().enumerate() {
            let chunk_num_1 = chunk_idx + 1;
            let spc = stsc_entries
                .iter()
                .rev()
                .find(|(fc, _)| *fc <= chunk_num_1)
                .map(|(_, s)| *s)
                .unwrap_or(sample_count);
            let mut cursor = chunk_base;
            for _ in 0..spc {
                if sample_offsets.len() >= sample_count {
                    break;
                }
                let idx = sample_offsets.len();
                let next_cursor = cursor
                    .checked_add(sizes[idx] as u64)
                    .ok_or("sample offset overflow")?;
                if next_cursor > file_len {
                    return Err("sample extends past end of MP4".into());
                }
                sample_offsets.push(cursor);
                cursor = next_cursor;
            }
        }
        if sample_offsets.len() != sample_count {
            return Err("stsc/stco sample count mismatch".into());
        }

        // Compute per-sample start/end timestamps in microseconds (u128 intermediate avoids
        // overflow on corrupted/long MP4 tick sums).
        let mut sample_pts_us = Vec::with_capacity(sample_count + 1);
        let mut ticks_acc: u64 = 0;
        let ts = timescale.max(1) as u128;
        for &d in &durations {
            sample_pts_us.push(((ticks_acc as u128 * 1_000_000) / ts).min(u64::MAX as u128) as u64);
            ticks_acc = ticks_acc.saturating_add(d as u64);
        }
        let source_duration_us = ((ticks_acc as u128 * 1_000_000) / ts).min(u64::MAX as u128) as u64;
        sample_pts_us.push(source_duration_us);

        // Snap start back to the greatest keyframe with pts <= start_us.
        let start_us_clamped = start_us.min(source_duration_us);
        let end_us_clamped = end_us.max(start_us_clamped).min(source_duration_us);

        let mut start_idx = 0usize;
        for i in 0..sample_count {
            if sample_pts_us[i] <= start_us_clamped && is_key[i] {
                start_idx = i;
            }
            if sample_pts_us[i] > start_us_clamped {
                break;
            }
        }
        let mut end_idx = sample_count;
        for i in (start_idx + 1)..sample_count {
            if sample_pts_us[i] >= end_us_clamped {
                end_idx = i;
                break;
            }
        }
        if end_idx <= start_idx {
            end_idx = (start_idx + 1).min(sample_count);
        }

        // Validate every selected sample's byte range against file_len without reading payloads.
        let mut sel_offsets = Vec::with_capacity(end_idx - start_idx);
        let mut sel_durations = Vec::with_capacity(end_idx - start_idx);
        let mut sel_sizes = Vec::with_capacity(end_idx - start_idx);
        let mut sel_is_key = Vec::with_capacity(end_idx - start_idx);
        let mut keyframe_ms = Vec::new();
        let actual_start_us = sample_pts_us[start_idx];
        let actual_end_us = sample_pts_us[end_idx];

        for i in start_idx..end_idx {
            let size = sizes[i] as u64;
            let end_off = sample_offsets[i]
                .checked_add(size)
                .ok_or("sample offset overflow")?;
            if end_off > file_len {
                return Err("MP4 sample extends past end of file".into());
            }
            sel_offsets.push(sample_offsets[i]);
            sel_durations.push(durations[i]);
            sel_sizes.push(sizes[i]);
            sel_is_key.push(is_key[i]);
            if is_key[i] {
                keyframe_ms.push(sample_pts_us[i].saturating_sub(actual_start_us) / 1000);
            }
        }

        return Ok(TrimmedVideoMeta {
            meta: VideoTrackMeta {
                entry_tag: entry_box.tag,
                config_tag: cfg_box.tag,
                config_payload: cfg_box.payload.to_vec(),
                width,
                height,
                timescale,
                durations: sel_durations,
                sizes: sel_sizes,
                is_key: sel_is_key,
            },
            sample_offsets: sel_offsets,
            keyframe_ms,
            actual_start_us,
            actual_end_us,
            source_duration_us,
        });
    }

    Err("MP4 contains no video track".into())
}

/// Read a GOP-aligned trimmed video slice `[start_us, end_us]` directly from a saved MP4 on disk.
/// Snaps `start_us` back to the nearest keyframe at or before `start_us` so the resulting clip
/// is 100% lossless and immediately decodable.
pub fn read_video_slice(path: &Path, start_us: u64, end_us: u64) -> Result<TrimmedVideoSlice, String> {
    let trimmed = read_video_slice_meta(path, start_us, end_us)?;
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut samples = Vec::with_capacity(trimmed.meta.sizes.len());
    for i in 0..trimmed.meta.sizes.len() {
        let mut data = vec![0u8; trimmed.meta.sizes[i] as usize];
        file.seek(SeekFrom::Start(trimmed.sample_offsets[i]))
            .map_err(|e| format!("seek video sample: {e}"))?;
        file.read_exact(&mut data)
            .map_err(|e| format!("read video sample: {e}"))?;
        samples.push(FormattedVideoSample {
            duration: trimmed.meta.durations[i],
            is_keyframe: trimmed.meta.is_key[i],
            data,
        });
    }
    Ok(TrimmedVideoSlice {
        track: FormattedVideoTrack {
            entry_tag: trimmed.meta.entry_tag,
            config_tag: trimmed.meta.config_tag,
            config_payload: trimmed.meta.config_payload,
            width: trimmed.meta.width,
            height: trimmed.meta.height,
            timescale: trimmed.meta.timescale,
            samples,
        },
        actual_start_us: trimmed.actual_start_us,
        actual_end_us: trimmed.actual_end_us,
        source_duration_us: trimmed.source_duration_us,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_h264_keyframe(pts_us: i64) -> VideoInputFrame {
        // Minimal Annex B: SPS (type 7) + PPS (type 8) + IDR (type 5)
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0, 0x11, 0x22]);
        VideoInputFrame { pts_us, is_keyframe: true, data: data.into(), description: None }
    }

    fn fake_h264_delta(pts_us: i64) -> VideoInputFrame {
        let data = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x33, 0x44];
        VideoInputFrame { pts_us, is_keyframe: false, data: data.into(), description: None }
    }

    fn fake_hevc_keyframe(pts_us: i64) -> VideoInputFrame {
        // VPS (32 -> 0x40 0x01), SPS (33 -> 0x42 0x01 + 13 bytes), PPS (34 -> 0x44 0x01), IDR (19 -> 0x26 0x01)
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
        data.extend_from_slice(&[
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
            0x03, 0x00, 0x00, 0x03, 0x00, 0x99,
        ]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73, 0xD1]);
        data.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01, 0x02, 0x03]);
        VideoInputFrame { pts_us, is_keyframe: true, data: data.into(), description: None }
    }

    fn fake_av1_keyframe(pts_us: i64) -> VideoInputFrame {
        // Sequence Header OBU (type 1 -> 0x0A, size 4) + Frame OBU (type 6 -> 0x32, size 4)
        let data = vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x42, 0x32, 0x04, 0x10, 0x20, 0x30, 0x40];
        VideoInputFrame { pts_us, is_keyframe: true, data: data.into(), description: None }
    }

    #[test]
    fn mux_and_trim_h264_triple_track_faststart() {
        let dir = std::env::temp_dir().join(format!("decibell_mp4_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("triple.mp4");

        let mut frames = Vec::new();
        for i in 0..60 {
            let pts = i as i64 * 100_000; // 10 fps = 6 seconds total, keyframe every 2 s (20 frames)
            if i % 20 == 0 {
                frames.push(fake_h264_keyframe(pts));
            } else {
                frames.push(fake_h264_delta(pts));
            }
        }

        let opus_pkt = vec![0xFC, 0xFF, 0xFE]; // valid minimal Opus TOC silence packet
        let tracks = vec![
            OpusAudioTrack { name: "Mixed Audio".into(), packets: vec![opus_pkt.clone(); 300] },
            OpusAudioTrack { name: "Stream Audio".into(), packets: vec![opus_pkt.clone(); 300] },
            OpusAudioTrack { name: "Voice Chat".into(), packets: vec![opus_pkt; 300] },
        ];

        let size = write_mp4(&path, ClipVideoCodec::H264, 3840, 2160, &frames, &tracks).unwrap();
        assert!(size > 0);

        // Verify faststart: ftyp -> moov -> mdat order.
        let bytes = std::fs::read(&path).unwrap();
        let top = iter_boxes(&bytes);
        assert_eq!(top.len(), 3);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");

        // Verify 4 tracks (1 video + 3 audio).
        let traks: Vec<_> = iter_boxes(top[1].payload).into_iter().filter(|b| &b.tag == b"trak").collect();
        assert_eq!(traks.len(), 4);

        // Verify 500 ms interleaving: 6 s clip has >= 10 chunks per track and audio chunk 0
        // precedes video chunk 0 inside mdat (preventing coarse-interleave player deadlocks).
        let stco_offsets = |trak: &[u8]| -> Vec<u32> {
            let mdia = find_box(trak, b"mdia").unwrap();
            let minf = find_box(mdia, b"minf").unwrap();
            let stbl = find_box(minf, b"stbl").unwrap();
            let stco = find_box(stbl, b"stco").unwrap();
            let n = read_be_u32(&stco[4..8]).unwrap() as usize;
            (0..n).map(|i| read_be_u32(&stco[8 + i * 4..12 + i * 4]).unwrap()).collect()
        };
        let v_offs = stco_offsets(traks[0].payload);
        let a_offs = stco_offsets(traks[1].payload);
        assert!(v_offs.len() >= 20, "expected >= 20 interleaved video chunks, got {}", v_offs.len());
        assert_eq!(a_offs.len(), 25, "300 packets / 12 per 240ms chunk = 25 audio chunks");
        assert!(a_offs[0] < v_offs[0], "audio chunk 0 should precede video chunk 0 in mdat");
        assert!(v_offs[0] < a_offs[1], "video chunk 0 should precede audio chunk 1 in mdat");

        // Trim from 2.5s to 4.5s -> should snap start back to keyframe at 2.0s (frame 20).
        let sliced = read_video_slice(&path, 2_500_000, 4_500_000).unwrap();
        assert_eq!(sliced.actual_start_us, 2_000_000);
        assert_eq!(sliced.actual_end_us, 4_500_000);
        assert_eq!(sliced.track.samples.len(), 25);
        assert!(sliced.track.samples[0].is_keyframe);
        assert_eq!(sliced.track.width, 3840);
        assert_eq!(sliced.track.height, 2160);

        // Re-mux trimmed slice into single-track MP4.
        let trimmed_path = dir.join("trimmed.mp4");
        write_formatted_mp4(&trimmed_path, &sliced.track, &tracks[..1]).unwrap();
        let re_read = read_video_slice(&trimmed_path, 0, 10_000_000).unwrap();
        assert_eq!(re_read.track.samples.len(), 25);

        // Verify 320-byte (0x00000140) length-prefixed HVCC NAL is NOT misclassified as Annex B!
        let mut nal_320 = vec![0x26u8, 0x01]; // HEVC IDR_W_RADL header
        nal_320.resize(320, 0xAB);
        let mut lp_320 = Vec::with_capacity(4 + 320);
        lp_320.extend_from_slice(&(320u32).to_be_bytes()); // starts with 00 00 01 40!
        lp_320.extend_from_slice(&nal_320);
        let parsed_320 = split_nals_for_codec(&lp_320, ClipVideoCodec::Hevc, false);
        assert_eq!(parsed_320.len(), 1);
        assert_eq!(parsed_320[0], nal_320.as_slice());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mux_hevc_and_av1_roundtrip() {
        let dir = std::env::temp_dir().join(format!("decibell_mp4_codecs_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let hevc_path = dir.join("hevc.mp4");
        let hevc_frames = vec![fake_hevc_keyframe(0), fake_hevc_keyframe(33_333)];
        write_mp4(&hevc_path, ClipVideoCodec::Hevc, 2560, 1440, &hevc_frames, &[]).unwrap();
        let hevc_slice = read_video_slice(&hevc_path, 0, 1_000_000).unwrap();
        assert_eq!(&hevc_slice.track.entry_tag, b"hvc1");
        assert_eq!(&hevc_slice.track.config_tag, b"hvcC");
        assert_eq!(hevc_slice.track.samples.len(), 2);

        let av1_path = dir.join("av1.mp4");
        let av1_frames = vec![fake_av1_keyframe(0), fake_av1_keyframe(16_666)];
        write_mp4(&av1_path, ClipVideoCodec::Av1, 1920, 1080, &av1_frames, &[]).unwrap();
        let av1_slice = read_video_slice(&av1_path, 0, 1_000_000).unwrap();
        assert_eq!(&av1_slice.track.entry_tag, b"av01");
        assert_eq!(&av1_slice.track.config_tag, b"av1C");
        assert_eq!(av1_slice.track.samples.len(), 2);

        // Verify 320-byte (0x00000140) length-prefixed HVCC NAL is NOT misclassified as Annex B!
        let mut nal_320 = vec![0x26u8, 0x01]; // HEVC IDR_W_RADL header
        nal_320.resize(320, 0xAB);
        let mut lp_320 = Vec::with_capacity(4 + 320);
        lp_320.extend_from_slice(&(320u32).to_be_bytes()); // starts with 00 00 01 40!
        lp_320.extend_from_slice(&nal_320);
        let parsed_320 = split_nals_for_codec(&lp_320, ClipVideoCodec::Hevc, false);
        assert_eq!(parsed_320.len(), 1);
        assert_eq!(parsed_320[0], nal_320.as_slice());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mux_linux_hvcc_and_nvenc_av1c_and_streaming_trim() {
        let dir = std::env::temp_dir().join(format!("decibell_mp4_linux_fmt_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // Linux HEVC: ISO hvcC description + 4-byte length-prefixed HVCC frame (no Annex B start codes).
        let hvcc = vec![1u8, 4, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 153, 0xF0, 0, 0xFC, 0xFF, 0xF8, 0xF8, 0, 0, 0x0F, 0];
        let hvcc_arc: Arc<[u8]> = hvcc.clone().into();
        // Length-prefixed IDR NAL (type 19: 0x26 0x01 + payload) + length-prefixed VPS (32, must be stripped).
        let mut hvcc_frame = Vec::new();
        hvcc_frame.extend_from_slice(&4u32.to_be_bytes());
        hvcc_frame.extend_from_slice(&[0x40, 0x01, 0xAA, 0xBB]); // VPS -> stripped
        hvcc_frame.extend_from_slice(&6u32.to_be_bytes());
        hvcc_frame.extend_from_slice(&[0x26, 0x01, 0x00, 0x00, 0x01, 0xFF]); // IDR containing 00 00 01!
        let f0 = VideoInputFrame {
            pts_us: 0,
            is_keyframe: true,
            data: hvcc_frame.clone().into(),
            description: Some(hvcc_arc.clone()),
        };
        let f1 = VideoInputFrame {
            pts_us: 5_000_000, // 5 s gap -> must NOT be clamped to 2 s!
            is_keyframe: true,
            data: hvcc_frame.into(),
            description: Some(hvcc_arc),
        };
        let hevc_path = dir.join("linux_hevc.mp4");
        write_mp4(&hevc_path, ClipVideoCodec::Hevc, 2560, 1440, &[f0, f1], &[]).unwrap();
        let meta = read_video_slice_meta(&hevc_path, 0, 10_000_000).unwrap();
        assert_eq!(meta.meta.config_payload, hvcc);
        assert_eq!(meta.meta.durations[0], 5 * VIDEO_TIMESCALE, "5 s gap preserved without 2 s clamp");
        assert_eq!(meta.meta.sizes[0], 4 + 6, "VPS stripped, IDR with embedded 00 00 01 preserved intact");

        // Streaming trim round-trip.
        let trimmed_path = dir.join("linux_hevc_trimmed.mp4");
        write_trimmed_mp4(&hevc_path, &trimmed_path, &meta, &[]).unwrap();
        let re = read_video_slice_meta(&trimmed_path, 0, 10_000_000).unwrap();
        assert_eq!(re.meta.sizes, meta.meta.sizes);

        // Linux NVENC AV1: pre-built av1C header (0x81 ...) + Sequence Header OBU inside desc.
        let av1c = vec![0x81u8, 0x0D, 0x0C, 0x00, 0x0A, 0x04, 0x00, 0x00, 0x00, 0x42];
        let av1_frame = VideoInputFrame {
            pts_us: 0,
            is_keyframe: true,
            data: vec![0x32, 0x04, 0x10, 0x20, 0x30, 0x40].into(),
            description: Some(av1c.clone().into()),
        };
        let av1_path = dir.join("linux_av1.mp4");
        write_mp4(&av1_path, ClipVideoCodec::Av1, 1920, 1080, &[av1_frame], &[]).unwrap();
        let av1_meta = read_video_slice_meta(&av1_path, 0, 1_000_000).unwrap();
        assert_eq!(av1_meta.meta.config_payload, av1c);

        // Verify SPS RBSP chroma_format_idc parser distinguishes 4:2:0 (1) vs 4:4:4 (3) on RExt profile.
        let sps_444 = [
            0x42, 0x01, 0x01, // NAL hdr + vps=0, max_sub=0, nested=1
            0x04, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 153, // RExt profile_idc=4, level=153
            0x90, // ue(0)=1, ue(3)=00100 -> bits: 1_00100_00 = 0x90 -> chroma_format_idc = 3
        ];
        assert_eq!(parse_hevc_sps_chroma_format(&sps_444), Some(3));
        let sps_420 = [
            0x42, 0x01, 0x01,
            0x04, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 153,
            0xA0, // ue(0)=1, ue(1)=010 -> bits: 1_010_0000 = 0xA0 -> chroma_format_idc = 1
        ];
        assert_eq!(parse_hevc_sps_chroma_format(&sps_420), Some(1));

        // Verify 320-byte (0x00000140) length-prefixed HVCC NAL is NOT misclassified as Annex B!
        let mut nal_320 = vec![0x26u8, 0x01]; // HEVC IDR_W_RADL header
        nal_320.resize(320, 0xAB);
        let mut lp_320 = Vec::with_capacity(4 + 320);
        lp_320.extend_from_slice(&(320u32).to_be_bytes()); // starts with 00 00 01 40!
        lp_320.extend_from_slice(&nal_320);
        let parsed_320 = split_nals_for_codec(&lp_320, ClipVideoCodec::Hevc, false);
        assert_eq!(parsed_320.len(), 1);
        assert_eq!(parsed_320[0], nal_320.as_slice());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
