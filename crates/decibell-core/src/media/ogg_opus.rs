//! RFC 7845 Ogg/Opus encoder and decoder for community soundboard clips.
//!
//! Uses `audiopus` (already linked by `decibell-core`) with pure-Rust Ogg page
//! framing and CRC32 so:
//! - Uploads are compact (~60 KB for a 5 s stereo clip at 96 kbps).
//! - The community server can authoritatively verify format and exact duration
//!   from `OpusHead` + final `granule_position` without linking FFmpeg.
//! - Playback decodes directly to 48 kHz `f32` PCM without FFmpeg overhead.

use std::sync::Arc;

use audiopus::{
    coder::{Decoder, Encoder},
    packet::Packet,
    Application, Bitrate, Channels, MutSignals, SampleRate,
};

pub const OPUS_SAMPLE_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz
const FADE_MS: usize = 5; // 5 ms anti-click cosine edge fade

/// Decoded 48 kHz soundboard clip ready for lock-free mixing.
#[derive(Clone, Debug)]
pub struct DecodedSoundboard {
    pub pcm_l: Arc<[f32]>,
    pub pcm_r: Arc<[f32]>,
    pub stereo: bool,
    pub rate: u32,
    pub duration_ms: u32,
}

impl DecodedSoundboard {
    pub fn len_frames(&self) -> usize {
        self.pcm_l.len()
    }
}

/// Standard Ogg CRC32 (polynomial 0x04c11db7, MSB-first, init 0, no final XOR).
fn ogg_crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for i in 0..256 {
            let mut r = (i as u32) << 24;
            for _ in 0..8 {
                if (r & 0x8000_0000) != 0 {
                    r = (r << 1) ^ 0x04c1_1db7;
                } else {
                    r <<= 1;
                }
            }
            t[i] = r;
        }
        t
    });
    let mut crc = 0u32;
    for &b in data {
        crc = (crc << 8) ^ table[(((crc >> 24) as u8) ^ b) as usize];
    }
    crc
}

fn write_ogg_page(
    out: &mut Vec<u8>,
    header_type: u8,
    granule_pos: i64,
    serial: u32,
    page_seq: u32,
    packets: &[&[u8]],
) {
    let mut seg_table: Vec<u8> = Vec::new();
    let mut body_len = 0usize;
    for pkt in packets {
        body_len += pkt.len();
        let mut rem = pkt.len();
        while rem >= 255 {
            seg_table.push(255);
            rem -= 255;
        }
        seg_table.push(rem as u8);
    }
    let page_start = out.len();
    out.reserve(27 + seg_table.len() + body_len);
    out.extend_from_slice(b"OggS");
    out.push(0); // stream_structure_version
    out.push(header_type);
    out.extend_from_slice(&granule_pos.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&page_seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    out.push(seg_table.len() as u8);
    out.extend_from_slice(&seg_table);
    for pkt in packets {
        out.extend_from_slice(pkt);
    }
    let crc = ogg_crc32(&out[page_start..]);
    out[page_start + 22..page_start + 26].copy_from_slice(&crc.to_le_bytes());
}

/// Apply a short 5 ms half-cosine fade-in and fade-out to avoid DC/edge clicks
/// on user-cropped clips.
fn apply_edge_fades(buf: &mut [f32]) {
    let fade = ((OPUS_SAMPLE_RATE as usize * FADE_MS) / 1000).min(buf.len() / 2);
    if fade == 0 {
        return;
    }
    for i in 0..fade {
        let u = i as f32 / fade as f32;
        let g = 0.5 * (1.0 - (std::f32::consts::PI * u).cos());
        buf[i] *= g;
    }
    let start = buf.len() - fade;
    for i in 0..fade {
        let u = (i + 1) as f32 / fade as f32;
        let g = 0.5 * (1.0 + (std::f32::consts::PI * u).cos());
        buf[start + i] *= g;
    }
}

/// Encode 48 kHz mono (`pcm_r = None`) or stereo (`pcm_r = Some`) float PCM
/// (`-1.0..=1.0`) into a valid RFC 7845 Ogg/Opus byte stream.
pub fn encode_ogg_opus(
    pcm_l: &[f32],
    pcm_r: Option<&[f32]>,
    bitrate_bps: i32,
) -> Result<Vec<u8>, String> {
    if pcm_l.is_empty() {
        return Err("audio slice is empty".into());
    }
    let stereo = match pcm_r {
        Some(r) => {
            if r.len() != pcm_l.len() {
                return Err("left and right channels differ in length".into());
            }
            true
        }
        None => false,
    };
    let channels = if stereo { Channels::Stereo } else { Channels::Mono };
    let ch_count: usize = if stereo { 2 } else { 1 };

    let mut enc = Encoder::new(SampleRate::Hz48000, channels, Application::Audio)
        .map_err(|e| format!("opus encoder init failed: {e}"))?;
    enc.set_bitrate(Bitrate::BitsPerSecond(bitrate_bps.clamp(24_000, 192_000)))
        .map_err(|e| format!("opus set_bitrate failed: {e}"))?;
    let pre_skip = enc.lookahead().unwrap_or(312).min(u16::MAX as u32) as usize;

    let mut left = pcm_l.to_vec();
    apply_edge_fades(&mut left);
    let mut right = pcm_r.map(|r| {
        let mut v = r.to_vec();
        apply_edge_fades(&mut v);
        v
    });

    // Pad with `pre_skip` trailing silence so the decoder drains the very last samples.
    let orig_frames = left.len();
    let total_input_frames = orig_frames + pre_skip;
    let padded_frames = total_input_frames.div_ceil(FRAME_SAMPLES) * FRAME_SAMPLES;
    left.resize(padded_frames, 0.0);
    if let Some(ref mut r) = right {
        r.resize(padded_frames, 0.0);
    }

    let mut opus_packets: Vec<Vec<u8>> = Vec::with_capacity(padded_frames / FRAME_SAMPLES);
    let mut interleaved = vec![0.0f32; FRAME_SAMPLES * ch_count];
    let mut pkt_buf = vec![0u8; 4000];

    for frame_start in (0..padded_frames).step_by(FRAME_SAMPLES) {
        if let Some(ref r) = right {
            for i in 0..FRAME_SAMPLES {
                interleaved[i * 2] = left[frame_start + i].clamp(-1.0, 1.0);
                interleaved[i * 2 + 1] = r[frame_start + i].clamp(-1.0, 1.0);
            }
        } else {
            for i in 0..FRAME_SAMPLES {
                interleaved[i] = left[frame_start + i].clamp(-1.0, 1.0);
            }
        }
        let n = enc
            .encode_float(&interleaved, &mut pkt_buf)
            .map_err(|e| format!("opus encode failed: {e}"))?;
        opus_packets.push(pkt_buf[..n].to_vec());
    }

    // Build Ogg stream: OpusHead (BOS) + OpusTags + audio pages (EOS on final).
    let serial: u32 = 0x4442_5342; // "DBSB"
    let mut out = Vec::with_capacity(opus_packets.iter().map(|p| p.len() + 4).sum::<usize>() + 256);

    // Page 0: OpusHead (19 bytes)
    let mut opus_head = Vec::with_capacity(19);
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1); // version
    opus_head.push(ch_count as u8);
    opus_head.extend_from_slice(&(pre_skip as u16).to_le_bytes());
    opus_head.extend_from_slice(&OPUS_SAMPLE_RATE.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    opus_head.push(0); // channel mapping family 0
    write_ogg_page(&mut out, 0x02, 0, serial, 0, &[&opus_head]);

    // Page 1: OpusTags
    let vendor = b"decibell";
    let mut opus_tags = Vec::with_capacity(16 + vendor.len());
    opus_tags.extend_from_slice(b"OpusTags");
    opus_tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    opus_tags.extend_from_slice(vendor);
    opus_tags.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
    write_ogg_page(&mut out, 0x00, 0, serial, 1, &[&opus_tags]);

    // Audio pages: batch up to 25 packets (~500 ms) per page so segment count stays well under 255.
    const PACKETS_PER_PAGE: usize = 25;
    let final_granule = (pre_skip + orig_frames) as i64;
    let mut page_seq = 2u32;
    let mut encoded_frames = 0i64;
    let total_packets = opus_packets.len();
    let mut idx = 0usize;

    while idx < total_packets {
        let end = (idx + PACKETS_PER_PAGE).min(total_packets);
        let is_last = end == total_packets;
        let slice_refs: Vec<&[u8]> = opus_packets[idx..end].iter().map(|v| v.as_slice()).collect();
        encoded_frames += ((end - idx) * FRAME_SAMPLES) as i64;
        let granule = if is_last {
            final_granule
        } else {
            encoded_frames.min(final_granule)
        };
        let header_type = if is_last { 0x04 } else { 0x00 };
        write_ogg_page(&mut out, header_type, granule, serial, page_seq, &slice_refs);
        page_seq += 1;
        idx = end;
    }

    Ok(out)
}

/// Decode an RFC 7845 Ogg/Opus byte stream into 48 kHz float PCM.
pub fn decode_ogg_opus(bytes: &[u8]) -> Result<DecodedSoundboard, String> {
    let mut pos = 0usize;
    let mut serial: Option<u32> = None;
    let mut channels: u8 = 0;
    let mut pre_skip: usize = 0;
    let mut have_head = false;
    let mut have_tags = false;
    let mut last_granule: i64 = -1;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut cur_pkt: Vec<u8> = Vec::new();
    let mut pkt_idx = 0usize;

    while pos < bytes.len() {
        if pos + 27 > bytes.len() {
            return Err("truncated Ogg page header".into());
        }
        if &bytes[pos..pos + 4] != b"OggS" {
            return Err("invalid Ogg signature".into());
        }
        if bytes[pos + 4] != 0 {
            return Err("unsupported Ogg version".into());
        }
        let header_type = bytes[pos + 5];
        let granule = i64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().unwrap());
        let page_serial = u32::from_le_bytes(bytes[pos + 14..pos + 18].try_into().unwrap());
        let seg_count = bytes[pos + 26] as usize;
        if pos + 27 + seg_count > bytes.len() {
            return Err("truncated Ogg segment table".into());
        }
        match serial {
            None => serial = Some(page_serial),
            Some(s) if s != page_serial => return Err("multi-stream Ogg not supported".into()),
            _ => {}
        }
        let segs = &bytes[pos + 27..pos + 27 + seg_count];
        let payload_len: usize = segs.iter().map(|&s| s as usize).sum();
        let body_start = pos + 27 + seg_count;
        if body_start + payload_len > bytes.len() {
            return Err("truncated Ogg page body".into());
        }

        let mut cursor = body_start;
        for &seg in segs {
            let n = seg as usize;
            cur_pkt.extend_from_slice(&bytes[cursor..cursor + n]);
            cursor += n;
            if seg < 255 {
                let finished = std::mem::take(&mut cur_pkt);
                if pkt_idx == 0 {
                    if finished.len() < 19 || &finished[..8] != b"OpusHead" {
                        return Err("missing OpusHead".into());
                    }
                    channels = finished[9];
                    if !(1..=2).contains(&channels) {
                        return Err(format!("unsupported channel count {channels}"));
                    }
                    pre_skip = u16::from_le_bytes([finished[10], finished[11]]) as usize;
                    have_head = true;
                } else if pkt_idx == 1 {
                    if finished.len() < 8 || &finished[..8] != b"OpusTags" {
                        return Err("missing OpusTags".into());
                    }
                    have_tags = true;
                } else if !finished.is_empty() {
                    packets.push(finished);
                }
                pkt_idx += 1;
            }
        }

        if pkt_idx > 2 && granule >= 0 {
            last_granule = granule;
        }
        pos = body_start + payload_len;
        if (header_type & 0x04) != 0 {
            break;
        }
    }

    if !have_head || !have_tags || packets.is_empty() {
        return Err("incomplete Ogg/Opus stream".into());
    }

    let stereo = channels == 2;
    let dec_ch = if stereo { Channels::Stereo } else { Channels::Mono };
    let mut dec = Decoder::new(SampleRate::Hz48000, dec_ch)
        .map_err(|e| format!("opus decoder init failed: {e}"))?;

    // Max Opus frame is 120 ms = 5760 samples/channel.
    const MAX_OPUS_FRAME: usize = 5760;
    let mut frame_buf = vec![0.0f32; MAX_OPUS_FRAME * channels as usize];
    let mut pcm_l: Vec<f32> = Vec::with_capacity(packets.len() * FRAME_SAMPLES);
    let mut pcm_r: Vec<f32> = if stereo {
        Vec::with_capacity(packets.len() * FRAME_SAMPLES)
    } else {
        Vec::new()
    };

    for pkt in &packets {
        let packet = Packet::try_from(pkt.as_slice())
            .map_err(|e| format!("invalid opus packet: {e}"))?;
        let out_sig = MutSignals::try_from(frame_buf.as_mut_slice())
            .map_err(|e| format!("opus output buffer error: {e}"))?;
        let decoded_frames = dec
            .decode_float(Some(packet), out_sig, false)
            .map_err(|e| format!("opus decode failed: {e}"))?;
        if stereo {
            for i in 0..decoded_frames {
                pcm_l.push(frame_buf[i * 2]);
                pcm_r.push(frame_buf[i * 2 + 1]);
            }
        } else {
            pcm_l.extend_from_slice(&frame_buf[..decoded_frames]);
        }
    }

    if pre_skip >= pcm_l.len() {
        return Err("Opus stream shorter than pre_skip".into());
    }
    pcm_l.drain(..pre_skip);
    if stereo {
        pcm_r.drain(..pre_skip);
    }

    if last_granule > pre_skip as i64 {
        let exact_frames = (last_granule - pre_skip as i64) as usize;
        if exact_frames < pcm_l.len() {
            pcm_l.truncate(exact_frames);
            if stereo {
                pcm_r.truncate(exact_frames);
            }
        }
    }

    if pcm_l.is_empty() {
        return Err("decoded soundboard is empty".into());
    }

    let duration_ms = ((pcm_l.len() as u64 * 1000 + 24_000) / OPUS_SAMPLE_RATE as u64).max(1) as u32;
    let arc_l: Arc<[f32]> = pcm_l.into();
    let arc_r: Arc<[f32]> = if stereo { pcm_r.into() } else { Arc::clone(&arc_l) };

    Ok(DecodedSoundboard {
        pcm_l: arc_l,
        pcm_r: arc_r,
        stereo,
        rate: OPUS_SAMPLE_RATE,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, frames: usize, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * i as f32 / OPUS_SAMPLE_RATE as f32).sin())
            .collect()
    }

    #[test]
    fn round_trip_stereo_and_mono_preserves_exact_length() {
        let frames = 48_000 + 1234; // ~1.0257 s (non-multiple of 960)
        let l = sine(440.0, frames, 0.5);
        let r = sine(660.0, frames, 0.4);

        let ogg_stereo = encode_ogg_opus(&l, Some(&r), 96_000).expect("encode stereo");
        assert!(ogg_stereo.starts_with(b"OggS"));
        assert!(ogg_stereo.len() < 25_000, "stereo 1s clip should be compact: {}", ogg_stereo.len());

        let dec = decode_ogg_opus(&ogg_stereo).expect("decode stereo");
        assert!(dec.stereo);
        assert_eq!(dec.len_frames(), frames);
        assert_eq!(dec.duration_ms, 1026);
        assert!(dec.pcm_l.iter().any(|&s| s.abs() > 0.2));
        assert!(dec.pcm_r.iter().any(|&s| s.abs() > 0.2));

        let ogg_mono = encode_ogg_opus(&l, None, 64_000).expect("encode mono");
        let dec_m = decode_ogg_opus(&ogg_mono).expect("decode mono");
        assert!(!dec_m.stereo);
        assert_eq!(dec_m.len_frames(), frames);
    }

    #[test]
    fn edge_fades_prevent_dc_step_clicks() {
        let mut dc = vec![0.8f32; 4800];
        apply_edge_fades(&mut dc);
        assert!(dc[0].abs() < 1e-4, "first sample should start at 0: {}", dc[0]);
        assert!(dc[dc.len() - 1].abs() < 1e-4, "last sample should end at 0: {}", dc[dc.len() - 1]);
        assert!((dc[2400] - 0.8).abs() < 1e-4, "middle stays at unity");
    }

    #[test]
    fn rejects_invalid_ogg_bytes() {
        assert!(decode_ogg_opus(b"not an ogg file").is_err());
        assert!(decode_ogg_opus(b"").is_err());
    }
}
