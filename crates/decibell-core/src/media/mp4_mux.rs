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

/// MPEG standard 90 kHz video clock (exact for 5, 15, 24, 25, 30, 60, 120 fps).
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Opus native 48 kHz audio clock.
pub const AUDIO_TIMESCALE: u32 = 48_000;
/// Standard libopus 48 kHz lookahead pre-skip (6.5 ms = 312 samples).
pub const OPUS_PRE_SKIP: u16 = 312;
/// 20 ms Opus frame duration at 48 kHz.
pub const OPUS_FRAME_SAMPLES: u32 = 960;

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

/// One compressed video frame in Decibell's wire format (Annex B for H.264/HEVC,
/// OBU temporal unit for AV1).
#[derive(Debug, Clone)]
pub struct VideoInputFrame {
    /// Monotonic presentation timestamp in microseconds (relative to clip start or epoch).
    pub pts_us: i64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
    /// Optional out-of-band codec description bytes (parameter sets / sequence header).
    pub description: Option<Vec<u8>>,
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

/// Convert raw wire-format video frames into an MP4-formatted video track and write a
/// faststart MP4 file to `dest`.
pub fn write_mp4(
    dest: &Path,
    codec: ClipVideoCodec,
    width: u32,
    height: u32,
    frames: &[VideoInputFrame],
    audio_tracks: &[OpusAudioTrack],
) -> Result<u64, String> {
    let video = format_video_track(codec, width, height, frames)?;
    write_formatted_mp4(dest, &video, audio_tracks)
}

/// Write a pre-formatted video track + 0..N Opus audio tracks into a faststart MP4 file
/// (`ftyp` + `moov` + `mdat`). Returns the written file size in bytes.
pub fn write_formatted_mp4(
    dest: &Path,
    video: &FormattedVideoTrack,
    audio_tracks: &[OpusAudioTrack],
) -> Result<u64, String> {
    if video.samples.is_empty() {
        return Err("cannot mux MP4 with zero video frames".into());
    }
    let ftyp = build_ftyp(video.entry_tag);

    // Prepare mdat payload layout: video samples concatenated, followed by each non-empty audio track.
    // All samples in each track live in a single contiguous chunk (or small GOP chunks) so stco stays tiny.
    let active_audio: Vec<&OpusAudioTrack> = audio_tracks.iter().filter(|t| !t.packets.is_empty()).collect();

    // Compute relative offsets inside mdat payload (after the 8-byte mdat header).
    let mut mdat_len: u64 = 0;
    let video_chunk_rel = mdat_len;
    for s in &video.samples {
        mdat_len += s.data.len() as u64;
    }
    let mut audio_chunk_rels = Vec::with_capacity(active_audio.len());
    for track in &active_audio {
        audio_chunk_rels.push(mdat_len);
        for pkt in &track.packets {
            mdat_len += pkt.len() as u64;
        }
    }

    // Use 64-bit mdat header if payload + 8 exceeds u32::MAX (defensive; clips are < 256 MiB).
    let mdat_header_len: u64 = if mdat_len + 8 <= u32::MAX as u64 { 8 } else { 16 };

    // Pass 1: build moov with 0 base offset to discover exact moov size.
    let use_co64 = (ftyp.len() as u64) + 1_048_576 + mdat_header_len + mdat_len > u32::MAX as u64;
    let dummy_moov = build_moov(video, &active_audio, 0, video_chunk_rel, &audio_chunk_rels, use_co64);
    let mdat_data_start = ftyp.len() as u64 + dummy_moov.len() as u64 + mdat_header_len;

    // Pass 2: build final moov with exact absolute chunk offsets (faststart!).
    let moov = build_moov(
        video,
        &active_audio,
        mdat_data_start,
        video_chunk_rel,
        &audio_chunk_rels,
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

    for s in &video.samples {
        writer.write_all(&s.data).map_err(|e| format!("write video sample: {e}"))?;
    }
    for track in &active_audio {
        for pkt in &track.packets {
            writer.write_all(pkt).map_err(|e| format!("write audio packet: {e}"))?;
        }
    }
    writer.flush().map_err(|e| format!("flush MP4: {e}"))?;
    let total_bytes = ftyp.len() as u64 + moov.len() as u64 + mdat_header_len + mdat_len;
    Ok(total_bytes)
}

/// Convert raw wire video frames (Annex B / OBU) into MP4 samples + codec configuration box.
pub fn format_video_track(
    codec: ClipVideoCodec,
    width: u32,
    height: u32,
    frames: &[VideoInputFrame],
) -> Result<FormattedVideoTrack, String> {
    // Start at the first keyframe so the clip is always cleanly decodable.
    let first_key = frames
        .iter()
        .position(|f| f.is_keyframe)
        .ok_or_else(|| "clip buffer contains no keyframe".to_string())?;
    let slice = &frames[first_key..];
    if slice.is_empty() {
        return Err("clip buffer contains no frames after keyframe".into());
    }

    let (config_payload, formatted_payloads) = match codec {
        ClipVideoCodec::H264 => format_h264_frames(slice)?,
        ClipVideoCodec::Hevc => format_hevc_frames(slice)?,
        ClipVideoCodec::Av1 => format_av1_frames(slice)?,
    };

    // Compute per-frame durations in 90 kHz ticks from PTS differences.
    let mut deltas_ticks: Vec<u32> = Vec::with_capacity(slice.len());
    let mut positive_deltas: Vec<u32> = Vec::with_capacity(slice.len());
    for pair in slice.windows(2) {
        let dt_us = (pair[1].pts_us - pair[0].pts_us).max(1_000) as u64;
        // Cap single frame gap at 2 s so a brief network drop doesn't stretch forever.
        let clamped_us = dt_us.min(2_000_000);
        let ticks = ((clamped_us * VIDEO_TIMESCALE as u64) / 1_000_000).max(1) as u32;
        deltas_ticks.push(ticks);
        positive_deltas.push(ticks);
    }
    let fallback_delta = if positive_deltas.is_empty() {
        VIDEO_TIMESCALE / 30
    } else {
        positive_deltas.sort_unstable();
        positive_deltas[positive_deltas.len() / 2]
    };
    deltas_ticks.push(fallback_delta);

    let samples = slice
        .iter()
        .zip(formatted_payloads)
        .zip(deltas_ticks)
        .map(|((f, data), duration)| FormattedVideoSample {
            duration,
            is_keyframe: f.is_keyframe,
            data,
        })
        .collect();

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

fn format_h264_frames(frames: &[VideoInputFrame]) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    // Scan description + keyframes for SPS (7) and PPS (8).
    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            for nal in split_annex_b_nals(desc) {
                match nal[0] & 0x1F {
                    7 if sps.is_none() => sps = Some(nal.to_vec()),
                    8 if pps.is_none() => pps = Some(nal.to_vec()),
                    _ => {}
                }
            }
        }
        for nal in split_annex_b_nals(&frame.data) {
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
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        // High profile extension: chroma_format = 1 (4:2:0), 8-bit luma/chroma, 0 SPS-ext.
        avcc.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0x00]);
    }

    // Convert each frame's Annex B NALs to 4-byte length-prefixed AVCC (stripping AUD / parameter sets).
    let mut out_frames = Vec::with_capacity(frames.len());
    for frame in frames {
        let mut buf = Vec::with_capacity(frame.data.len());
        for nal in split_annex_b_nals(&frame.data) {
            let nal_type = nal[0] & 0x1F;
            if matches!(nal_type, 7 | 8 | 9) {
                continue;
            }
            buf.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            buf.extend_from_slice(nal);
        }
        out_frames.push(buf);
    }

    Ok((avcc, out_frames))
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

fn format_hevc_frames(frames: &[VideoInputFrame]) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let mut vps: Option<Vec<u8>> = None;
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            for nal in split_annex_b_nals(desc) {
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
        for nal in split_annex_b_nals(&frame.data) {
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

    // Parse profile_tier_level from unescaped SPS RBSP (ITU-T H.265 §7.3.2.2.1):
    // bytes 0..2: NAL header
    // byte 2: sps_video_parameter_set_id(4) | sps_max_sub_layers_minus1(3) | sps_temporal_id_nesting_flag(1)
    // bytes 3..15: general_profile_space/tier/profile_idc (1B), compatibility_flags (4B),
    //              constraint_indicator_flags (6B), general_level_idc (1B).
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
        // Safe Main profile Level 5.1 fallback.
        (1, [0x60, 0, 0, 0], [0x90, 0, 0, 0, 0, 0], 153, 1, 1)
    };

    // Build hvcC box payload (ISO/IEC 14496-15 §8.3.3.1).
    let mut hvcc = Vec::with_capacity(64 + sps.len() + pps.len());
    hvcc.push(1); // configurationVersion
    hvcc.push(ptl_0);
    hvcc.extend_from_slice(&compat);
    hvcc.extend_from_slice(&constraint);
    hvcc.push(level_idc);
    hvcc.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    hvcc.push(0xFC); // parallelismType = 0
    // chromaFormat: 1 = 4:2:0 (3 = 4:4:4 when profile_idc == 4 RExt; decoders read exact chroma from SPS)
    let chroma_format: u8 = if (ptl_0 & 0x1F) == 4 { 3 } else { 1 };
    hvcc.push(0xFC | chroma_format);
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

    // Convert each frame's Annex B NALs to 4-byte length-prefixed HVCC (stripping VPS/SPS/PPS/AUD).
    let mut out_frames = Vec::with_capacity(frames.len());
    for frame in frames {
        let mut buf = Vec::with_capacity(frame.data.len());
        for nal in split_annex_b_nals(&frame.data) {
            if nal.len() < 2 {
                continue;
            }
            let nal_type = (nal[0] >> 1) & 0x3F;
            if matches!(nal_type, 32 | 33 | 34 | 35) {
                continue;
            }
            buf.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            buf.extend_from_slice(nal);
        }
        out_frames.push(buf);
    }

    Ok((hvcc, out_frames))
}

/// Read an unsigned LEB128 integer from `data[pos..]`, returning `(value, bytes_read)`.
fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value: usize = 0;
    for (i, &b) in data.iter().take(8).enumerate() {
        value |= ((b & 0x7F) as usize) << (i * 7);
        if (b & 0x80) == 0 {
            return Some((value, i + 1));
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
        let end = (pos + payload_len).min(data.len());
        out.push((obu_type, &data[start..end], &data[pos..end]));
        pos = end;
    }
    out
}

fn format_av1_frames(frames: &[VideoInputFrame]) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let mut seq_obu: Option<(Vec<u8>, Vec<u8>)> = None;

    for frame in frames.iter().filter(|f| f.is_keyframe) {
        if let Some(desc) = &frame.description {
            for (ty, full, payload) in parse_av1_obus(desc) {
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
    // Default level 5.1 (13) / tier 0 / 8-bit 4:2:0 when reduced/complex header; decoders read
    // exact parameters from the embedded configOBUs Sequence Header OBU.
    let seq_level_idx_0: u8 = 13;
    let mut av1c = Vec::with_capacity(4 + seq_full.len());
    av1c.push(0x81); // marker=1, version=1
    av1c.push((seq_profile << 5) | (seq_level_idx_0 & 0x1F));
    av1c.push(0x0C); // tier=0, high_bitdepth=0, twelve_bit=0, mono=0, sub_x=1, sub_y=1, pos=0
    av1c.push(0x00); // reserved + initial_presentation_delay_present=0
    av1c.extend_from_slice(&seq_full);

    // Strip Temporal Delimiter OBUs (type 2) per AV1-ISOBMFF §2.4.
    let mut out_frames = Vec::with_capacity(frames.len());
    for frame in frames {
        let obus = parse_av1_obus(&frame.data);
        if obus.is_empty() {
            out_frames.push(frame.data.clone());
        } else {
            let mut buf = Vec::with_capacity(frame.data.len());
            for (ty, full, _) in obus {
                if ty != 2 {
                    buf.extend_from_slice(full);
                }
            }
            out_frames.push(buf);
        }
    }

    Ok((av1c, out_frames))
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
    video: &FormattedVideoTrack,
    audio_tracks: &[&OpusAudioTrack],
    mdat_data_start: u64,
    video_chunk_rel: u64,
    audio_chunk_rels: &[u64],
    use_co64: bool,
) -> Vec<u8> {
    let video_dur_ticks: u64 = video.samples.iter().map(|s| s.duration as u64).sum();
    let movie_timescale: u32 = 1000; // ms
    let video_dur_ms = (video_dur_ticks * movie_timescale as u64) / video.timescale.max(1) as u64;
    let audio_max_ms = audio_tracks
        .iter()
        .map(|t| {
            let total_samples = t.packets.len() as u64 * OPUS_FRAME_SAMPLES as u64;
            let playable = total_samples.saturating_sub(OPUS_PRE_SKIP as u64);
            (playable * movie_timescale as u64) / AUDIO_TIMESCALE as u64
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
            mdat_data_start + video_chunk_rel,
            use_co64,
        );

        // Audio tracks (track_id = 2..)
        // Set alternate_group = 1 on every audio track so players treat them as selectable
        // tracks (playing Track 1 by default rather than summing Track 1+2+3 on top of each other).
        for (idx, (track, &rel)) in audio_tracks.iter().zip(audio_chunk_rels.iter()).enumerate() {
            let track_id = (2 + idx) as u32;
            let enabled = idx == 0;
            build_audio_trak(
                b,
                track_id,
                track,
                movie_timescale,
                mdat_data_start + rel,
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
    video: &FormattedVideoTrack,
    dur_ticks: u64,
    dur_ms: u64,
    chunk_offset: u64,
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
                    for s in &video.samples {
                        if let Some(last) = stts_runs.last_mut().filter(|(_, d)| *d == s.duration) {
                            last.0 += 1;
                        } else {
                            stts_runs.push((1, s.duration));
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
                        .samples
                        .iter()
                        .enumerate()
                        .filter_map(|(i, s)| s.is_keyframe.then_some((i + 1) as u32))
                        .collect();
                    if !keyframes.is_empty() {
                        push_full_box(st, b"stss", 0, 0, |ss| {
                            ss.extend_from_slice(&(keyframes.len() as u32).to_be_bytes());
                            for idx in keyframes {
                                ss.extend_from_slice(&idx.to_be_bytes());
                            }
                        });
                    }

                    // stsc (1 chunk holding all video samples)
                    push_full_box(st, b"stsc", 0, 0, |sc| {
                        sc.extend_from_slice(&1u32.to_be_bytes());
                        sc.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
                        sc.extend_from_slice(&(video.samples.len() as u32).to_be_bytes());
                        sc.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
                    });

                    // stsz
                    push_full_box(st, b"stsz", 0, 0, |sz| {
                        sz.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
                        sz.extend_from_slice(&(video.samples.len() as u32).to_be_bytes());
                        for s in &video.samples {
                            sz.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
                        }
                    });

                    // stco / co64
                    push_chunk_offset(st, chunk_offset, use_co64);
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
    chunk_offset: u64,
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

                    // stsc
                    push_full_box(st, b"stsc", 0, 0, |sc| {
                        sc.extend_from_slice(&1u32.to_be_bytes());
                        sc.extend_from_slice(&1u32.to_be_bytes());
                        sc.extend_from_slice(&(track.packets.len() as u32).to_be_bytes());
                        sc.extend_from_slice(&1u32.to_be_bytes());
                    });

                    // stsz
                    push_full_box(st, b"stsz", 0, 0, |sz| {
                        sz.extend_from_slice(&0u32.to_be_bytes());
                        sz.extend_from_slice(&(track.packets.len() as u32).to_be_bytes());
                        for pkt in &track.packets {
                            sz.extend_from_slice(&(pkt.len() as u32).to_be_bytes());
                        }
                    });

                    push_chunk_offset(st, chunk_offset, use_co64);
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

fn push_chunk_offset(out: &mut Vec<u8>, offset: u64, use_co64: bool) {
    if use_co64 {
        push_full_box(out, b"co64", 0, 0, |co| {
            co.extend_from_slice(&1u32.to_be_bytes());
            co.extend_from_slice(&offset.to_be_bytes());
        });
    } else {
        push_full_box(out, b"stco", 0, 0, |co| {
            co.extend_from_slice(&1u32.to_be_bytes());
            co.extend_from_slice(&(offset as u32).to_be_bytes());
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
        if total < hdr_len || pos + total > file_len {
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
        pos += total;
    }
    Err("MP4 has no moov box".into())
}

/// Read a GOP-aligned trimmed video slice `[start_us, end_us]` directly from a saved MP4 on disk.
/// Snaps `start_us` back to the nearest keyframe at or before `start_us` so the resulting clip
/// is 100% lossless and immediately decodable.
pub fn read_video_slice(path: &Path, start_us: u64, end_us: u64) -> Result<TrimmedVideoSlice, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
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

        // Parse stsz (sample sizes).
        let stsz = find_box(stbl, b"stsz").ok_or("missing stsz")?;
        if stsz.len() < 12 {
            return Err("short stsz".into());
        }
        let uniform_size = read_be_u32(&stsz[4..8]).unwrap_or(0);
        let sample_count = read_be_u32(&stsz[8..12]).unwrap_or(0) as usize;
        if sample_count == 0 {
            return Err("video track has 0 samples".into());
        }
        let mut sizes = Vec::with_capacity(sample_count);
        if uniform_size != 0 {
            sizes.resize(sample_count, uniform_size);
        } else {
            for i in 0..sample_count {
                let off = 12 + i * 4;
                sizes.push(read_be_u32(stsz.get(off..off + 4).ok_or("short stsz table")?).unwrap());
            }
        }

        // Parse stts (sample durations -> timestamps).
        let stts = find_box(stbl, b"stts").ok_or("missing stts")?;
        let stts_count = read_be_u32(stts.get(4..8).ok_or("short stts")?).unwrap() as usize;
        let mut durations = Vec::with_capacity(sample_count);
        for i in 0..stts_count {
            let off = 8 + i * 8;
            let count = read_be_u32(stts.get(off..off + 4).ok_or("short stts entry")?).unwrap() as usize;
            let delta = read_be_u32(stts.get(off + 4..off + 8).ok_or("short stts entry")?).unwrap();
            for _ in 0..count {
                if durations.len() < sample_count {
                    durations.push(delta);
                }
            }
        }
        while durations.len() < sample_count {
            durations.push(*durations.last().unwrap_or(&(timescale / 30)));
        }

        // Parse stss (1-based keyframe indices).
        let mut is_key = vec![false; sample_count];
        if let Some(stss) = find_box(stbl, b"stss") {
            let kcount = read_be_u32(stss.get(4..8).unwrap_or(&[])).unwrap_or(0) as usize;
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
            (0..count)
                .map(|i| read_be_u32(&stco[8 + i * 4..12 + i * 4]).unwrap() as u64)
                .collect()
        } else if let Some(co64) = find_box(stbl, b"co64") {
            let count = read_be_u32(co64.get(4..8).ok_or("short co64")?).unwrap() as usize;
            (0..count)
                .map(|i| read_be_u64(&co64[8 + i * 8..16 + i * 8]).unwrap())
                .collect()
        } else {
            return Err("missing stco/co64".into());
        };

        let stsc = find_box(stbl, b"stsc").ok_or("missing stsc")?;
        let stsc_count = read_be_u32(stsc.get(4..8).ok_or("short stsc")?).unwrap() as usize;
        let mut stsc_entries = Vec::with_capacity(stsc_count);
        for i in 0..stsc_count {
            let off = 8 + i * 12;
            let first_chunk = read_be_u32(stsc.get(off..off + 4).ok_or("short stsc")?).unwrap() as usize;
            let spc = read_be_u32(stsc.get(off + 4..off + 8).ok_or("short stsc")?).unwrap() as usize;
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
                sample_offsets.push(cursor);
                cursor += sizes[idx] as u64;
            }
        }
        if sample_offsets.len() != sample_count {
            return Err("stsc/stco sample count mismatch".into());
        }

        // Compute per-sample start/end timestamps in microseconds.
        let mut sample_pts_us = Vec::with_capacity(sample_count + 1);
        let mut ticks_acc: u64 = 0;
        for &d in &durations {
            sample_pts_us.push((ticks_acc * 1_000_000) / timescale as u64);
            ticks_acc += d as u64;
        }
        let source_duration_us = (ticks_acc * 1_000_000) / timescale as u64;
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

        // Read the selected compressed sample bytes from disk.
        let mut samples = Vec::with_capacity(end_idx - start_idx);
        for i in start_idx..end_idx {
            let mut data = vec![0u8; sizes[i] as usize];
            file.seek(SeekFrom::Start(sample_offsets[i]))
                .map_err(|e| format!("seek video sample: {e}"))?;
            file.read_exact(&mut data)
                .map_err(|e| format!("read video sample: {e}"))?;
            samples.push(FormattedVideoSample {
                duration: durations[i],
                is_keyframe: is_key[i],
                data,
            });
        }

        let actual_start_us = sample_pts_us[start_idx];
        let actual_end_us = sample_pts_us[end_idx];

        return Ok(TrimmedVideoSlice {
            track: FormattedVideoTrack {
                entry_tag: entry_box.tag,
                config_tag: cfg_box.tag,
                config_payload: cfg_box.payload.to_vec(),
                width,
                height,
                timescale,
                samples,
            },
            actual_start_us,
            actual_end_us,
            source_duration_us,
        });
    }

    Err("MP4 contains no video track".into())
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
        VideoInputFrame { pts_us, is_keyframe: true, data, description: None }
    }

    fn fake_h264_delta(pts_us: i64) -> VideoInputFrame {
        let data = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x33, 0x44];
        VideoInputFrame { pts_us, is_keyframe: false, data, description: None }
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
        VideoInputFrame { pts_us, is_keyframe: true, data, description: None }
    }

    fn fake_av1_keyframe(pts_us: i64) -> VideoInputFrame {
        // Sequence Header OBU (type 1 -> 0x0A, size 4) + Frame OBU (type 6 -> 0x32, size 4)
        let data = vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x42, 0x32, 0x04, 0x10, 0x20, 0x30, 0x40];
        VideoInputFrame { pts_us, is_keyframe: true, data, description: None }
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
