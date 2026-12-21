//! Playback of video and audio attachments for the Decibell GPUI client: the engine behind the
//! players in a message's card. Design, the codec matrix and the measurements:
//! `gpui-client/docs/media-design.md`.
//!
//! ```ignore
//! let player = Player::open(Open {
//!     source: Box::new(reader.blocking()),          // decibell_attachments::media::MediaReader
//!     video: Some(VideoHub::global(cx)),            // None: an audio attachment
//!     key: format!("media:{attachment_id}"),
//!     output: decibell_media::system_output(),      // the default device; its own stream
//!     start_at: 0, play: true, volume: 1.0, muted: false,
//!     on_change: Box::new(move || /* wake the UI: player.status() changed */),
//! });
//! VideoView::new(player.viewer().unwrap())          // in the card's render()
//! player.pause(); player.seek(12_000_000); player.set_volume(0.5, false);
//! player.position()                                 // microseconds, for the time display
//! drop(player);                                     // fades out, closes everything
//! ```
//!
//! # What exists when
//!
//! | State | Threads | Decoders | Device |
//! |---|---|---|---|
//! | No player | none | none | none |
//! | Playing | `decibell-media` (control: demux, audio decode; asleep unless a queue has room), `decibell-video-<n>` (asleep until the next picture is due), the device's callback thread | one video, one audio | one output stream |
//! | Paused | the first two, parked | kept (the next picture is in hand) | closed 250 ms after the fade-out |
//! | Ended | `decibell-media`, parked; the video thread leaves after 3 s | audio kept, video freed (the last picture stays) | closed |
//!
//! # The modules
//!
//! [`source`] (bytes in: a custom AVIO over `Read + Seek`), `demux` (FFmpeg's demuxers),
//! `audio` (decode and resample), [`render`] (the ring, the envelope that makes every
//! transition silent, the audio clock), [`output`] (the device), [`player`] (the control
//! thread, the video clock, commands).

mod audio;
mod demux;
mod ffi;
pub mod output;
pub mod player;
pub mod render;
pub mod source;

pub use demux::OpenError;
pub use output::{AudioOutput, DefaultDevice, Device, Recording, TestOutput, device_output, system_output};
pub use player::{Open, Phase, PlayStats, Player, Status, VideoInfo};
pub use source::Source;
pub use decibell_video::Orientation;

/// What a file is, read from its header without decoding anything: for a card that wants a
/// duration or a picture size the upload did not record.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    /// Microseconds; 0 when the container does not say.
    pub duration: i64,
    /// The codec and the picture's size as drawn (turned by `orientation`).
    pub video: Option<(decibell_video::Codec, u32, u32)>,
    /// How the stored picture is turned when drawn (the track's display matrix).
    pub orientation: decibell_video::Orientation,
    pub audio: Option<String>,
    pub container: String,
}

/// Opens `source` far enough to say what it is. Blocking (reads the header through `source`).
pub fn probe(source: Box<dyn Source>) -> Result<Probe, OpenError> {
    let demuxer = demux::Demuxer::open(source, Default::default())?;
    Ok(Probe {
        duration: demuxer.duration,
        video: demuxer
            .video
            .as_ref()
            .map(|video| (video.codec, video.width, video.height)),
        orientation: demuxer.video.as_ref().map(|video| video.orientation).unwrap_or_default(),
        audio: demuxer.audio.as_ref().map(|audio| audio.codec.clone()),
        container: demuxer.container.clone(),
    })
}

/// Decodes a sound file's audio track (WAV, MP3, OGG, Opus, FLAC, M4A, AAC, …) into mono
/// 16-bit PCM at `target_rate` Hz, capped at `max_secs` seconds (with a short fade-out if
/// truncated) so custom notification sounds can be any format without exhausting memory.
/// Blocking: call off the UI thread.
pub fn decode_audio_file(path: &std::path::Path, target_rate: u32, max_secs: f32) -> Result<Vec<i16>, OpenError> {
    let file = std::fs::File::open(path).map_err(|e| OpenError::Read(e.to_string()))?;
    decode_audio_to_mono_pcm(Box::new(file), target_rate, max_secs)
}

/// Decodes `source`'s audio track into mono 16-bit PCM at `target_rate` Hz, capped at
/// `max_secs` seconds. Blocking.
pub fn decode_audio_to_mono_pcm(source: Box<dyn Source>, target_rate: u32, max_secs: f32) -> Result<Vec<i16>, OpenError> {
    let mut demuxer = demux::Demuxer::open(source, Default::default())?;
    demuxer.drop_video();
    let Some((params, time_base, start)) = demuxer.audio_parameters() else {
        return Err(OpenError::Format("file has no audio track".into()));
    };
    let mut decoder = audio::AudioDecoder::open(params, time_base, start, target_rate)?;
    let max_samples = ((target_rate as f64) * (max_secs.max(0.1) as f64)).round() as usize;
    let mut pcm: Vec<i16> = Vec::new();
    let mut truncated = false;

    let mut drain = |decoder: &mut audio::AudioDecoder, pts: Option<i64>| -> Result<bool, OpenError> {
        while let Some(decoded) = decoder.receive(pts).map_err(OpenError::Format)? {
            for pair in decoded.samples.chunks_exact(render::CHANNELS) {
                if pcm.len() >= max_samples {
                    return Ok(true);
                }
                let mono = (pair[0] + pair[1]) * 0.5;
                pcm.push((mono.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
        Ok(false)
    };

    loop {
        match demuxer.read()? {
            demux::Read::Video { .. } => {}
            demux::Read::Audio { pts } => {
                decoder.send(demuxer.packet()).map_err(OpenError::Format)?;
                if drain(&mut decoder, pts)? {
                    truncated = true;
                    break;
                }
            }
            demux::Read::End => {
                decoder.send(std::ptr::null()).map_err(OpenError::Format)?;
                if drain(&mut decoder, None)? {
                    truncated = true;
                }
                break;
            }
        }
    }

    if pcm.is_empty() {
        return Err(OpenError::Format("audio track is empty".into()));
    }
    if truncated {
        // 15 ms cosine fade-out so a capped custom file never ends in an abrupt click.
        let fade = ((target_rate as usize * 15) / 1000).min(pcm.len());
        let start_idx = pcm.len() - fade;
        for (i, sample) in pcm[start_idx..].iter_mut().enumerate() {
            let u = i as f32 / fade.max(1) as f32;
            let gain = 0.5 * (1.0 + (std::f32::consts::PI * u).cos());
            *sample = (*sample as f32 * gain).round() as i16;
        }
    }
    Ok(pcm)
}

/// Decoded 48 kHz float PCM for the soundboard cropper / previewer.
#[derive(Clone, Debug)]
pub struct DecodedStereoAudio {
    pub pcm_l: Vec<f32>,
    pub pcm_r: Vec<f32>,
    pub stereo: bool,
    pub rate: u32,
    pub duration_ms: u32,
    /// Pre-computed peak amplitudes (`0.0..=1.0`) for waveform rendering.
    pub peaks: Vec<f32>,
}

/// Decodes a sound file's audio track (WAV, MP3, OGG, Opus, FLAC, M4A, AAC, WebM, …)
/// into 48 kHz float PCM (preserving stereo separation if L != R) + waveform peaks,
/// capped at `max_secs` seconds. Blocking: call off the UI thread.
pub fn decode_audio_file_stereo(
    path: &std::path::Path,
    target_rate: u32,
    max_secs: f32,
    peak_buckets: usize,
) -> Result<DecodedStereoAudio, OpenError> {
    let file = std::fs::File::open(path).map_err(|e| OpenError::Read(e.to_string()))?;
    decode_audio_to_stereo_pcm(Box::new(file), target_rate, max_secs, peak_buckets)
}

pub fn decode_audio_to_stereo_pcm(
    source: Box<dyn Source>,
    target_rate: u32,
    max_secs: f32,
    peak_buckets: usize,
) -> Result<DecodedStereoAudio, OpenError> {
    let mut demuxer = demux::Demuxer::open(source, Default::default())?;
    demuxer.drop_video();
    let Some((params, time_base, start)) = demuxer.audio_parameters() else {
        return Err(OpenError::Format("file has no audio track".into()));
    };
    let mut decoder = audio::AudioDecoder::open(params, time_base, start, target_rate)?;
    let max_samples = ((target_rate as f64) * (max_secs.max(0.1) as f64)).round() as usize;
    let mut pcm_l: Vec<f32> = Vec::new();
    let mut pcm_r: Vec<f32> = Vec::new();

    let mut drain = |decoder: &mut audio::AudioDecoder, pts: Option<i64>| -> Result<bool, OpenError> {
        while let Some(decoded) = decoder.receive(pts).map_err(OpenError::Format)? {
            for pair in decoded.samples.chunks_exact(render::CHANNELS) {
                if pcm_l.len() >= max_samples {
                    return Ok(true);
                }
                pcm_l.push(pair[0].clamp(-1.0, 1.0));
                pcm_r.push(pair[1].clamp(-1.0, 1.0));
            }
        }
        Ok(false)
    };

    loop {
        match demuxer.read()? {
            demux::Read::Video { .. } => {}
            demux::Read::Audio { pts } => {
                decoder.send(demuxer.packet()).map_err(OpenError::Format)?;
                if drain(&mut decoder, pts)? {
                    break;
                }
            }
            demux::Read::End => {
                decoder.send(std::ptr::null()).map_err(OpenError::Format)?;
                let _ = drain(&mut decoder, None)?;
                break;
            }
        }
    }

    if pcm_l.is_empty() {
        return Err(OpenError::Format("audio track is empty".into()));
    }
    let stereo = pcm_l.iter().zip(pcm_r.iter()).any(|(l, r)| (l - r).abs() > 1e-4);
    let duration_ms = ((pcm_l.len() as u64 * 1000 + (target_rate as u64 / 2)) / target_rate as u64).max(1) as u32;
    let peaks = compute_waveform_peaks(&pcm_l, &pcm_r, peak_buckets.max(32));
    Ok(DecodedStereoAudio { pcm_l, pcm_r, stereo, rate: target_rate, duration_ms, peaks })
}

/// Downsample audio to `buckets` peak amplitudes (`0.0..=1.0`) for crisp waveform rendering.
pub fn compute_waveform_peaks(pcm_l: &[f32], pcm_r: &[f32], buckets: usize) -> Vec<f32> {
    if pcm_l.is_empty() || buckets == 0 {
        return Vec::new();
    }
    let n = pcm_l.len();
    let mut out = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let start = (b * n) / buckets;
        let end = (((b + 1) * n) / buckets).max(start + 1).min(n);
        let mut peak = 0.0f32;
        for i in start..end {
            let a = pcm_l[i].abs().max(pcm_r.get(i).copied().unwrap_or(0.0).abs());
            if a > peak {
                peak = a;
            }
        }
        out.push(peak.clamp(0.0, 1.0));
    }
    out
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    #[test]
    fn decodes_common_audio_formats_to_mono_pcm() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/assets");
        for name in ["s16.wav", "cbr.mp3", "opus.ogg", "flac.flac"] {
            let pcm = decode_audio_file(&dir.join(name), 48_000, 15.0)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!pcm.is_empty(), "{name} decoded empty");
            assert!(pcm.iter().any(|&s| s.abs() > 100), "{name} decoded silence");
        }
    }
}
