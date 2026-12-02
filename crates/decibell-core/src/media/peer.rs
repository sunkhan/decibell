// Per-remote-peer audio state.
//
// Each peer owns an independent {jitter buffer → Opus decoder → resampler →
// ring buffer} chain. The output audio callback holds a snapshot (via ArcSwap)
// of all peers' ring-buffer consumers and sums them sample-by-sample. This
// replaces the older "decode-all-then-mix-into-one-shared-ring" design that
// stalled every listener on the slowest decoder.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ringbuf::{HeapCons, HeapProd, HeapRb, traits::{Observer, Split}};
use rubato::{Resampler, SincFixedOut};

use super::audio_device::{make_sinc_resampler, soft_clip};
use super::codec::{OpusDecoder, StereoOpusDecoder, FRAME_SIZE, SAMPLE_RATE, STEREO_FRAME_SAMPLES};
use super::jitter::JitterBuffer;
use super::spatial::PeerSpatializer;
use super::speaking::SpeakingDetector;

// The Linux-only STREAM_AUDIO_DELAY_MS hold queue (1s) is gone. It
// compensated for the Tauri-era WebKitGTK MSE video player's ~1s buffer
// cushion; the Electron client decodes video with WebCodecs and paints
// immediately on every platform, so the hold had become a pure 1s+ audio
// lag behind video (reported as "stream audio is seconds behind").

/// ~1s of headroom at 48kHz stereo (or ~2s mono). Generous — the callback drains continuously.
pub const PEER_RING_CAP: usize = FRAME_SIZE * 48 * 2;

/// Consumer handle exposed to the output callback. Shared via ArcSwap list.
pub type PeerCons = Arc<std::sync::Mutex<HeapCons<i16>>>;

/// Lightweight snapshot entry for the output callback. Contains just what the
/// callback needs: the ring-buffer consumer and whether the ring carries
/// interleaved stereo (L, R) samples. (Username kept for diagnostics.)
#[derive(Clone)]
pub struct PeerOutput {
    pub username: String,
    pub cons: PeerCons,
    pub stereo: Arc<AtomicBool>,
}

pub struct PeerAudio {
    /// The sender's media key as text (their uid in decimal): events, the
    /// per-user volume lookup, diagnostics. Peers are held under the 32-byte
    /// id off the wire (`pipeline::PeerKey`).
    pub name: String,
    pub decoder: OpusDecoder,
    /// Lazily created when this peer sends stereo Studio Mode voice frames.
    pub stereo_decoder: Option<StereoOpusDecoder>,
    /// Per-peer 2D binaural spatializer (active when spatial audio is enabled).
    pub spatial: PeerSpatializer,
    pub speaking: SpeakingDetector,
    pub last_packet_time: Instant,

    pub voice_jitter: JitterBuffer,
    pub voice_drain_time: Instant,
    pub voice_underrun_logged: bool,
    /// Last time the speaking detector was fed a silent tick while idle
    /// (rate-limits those ticks to frame cadence under ring-level pacing).
    pub last_silent_tick: Instant,
    /// Set when the jitter buffer went idle; the next frame pushed into an
    /// empty ring gets a short fade-in so a talkspurt never starts with a
    /// step from digital silence (a 20ms VAD gate opens mid-waveform).
    pub onset_pending: bool,
    /// The last voice frame of the talkspurt was faded out here (its flagged
    /// tail was already buffered behind it): the tail then plays as silence.
    pub talkspurt_faded: bool,
    /// The level a running concealment (an underrun's PLC, faded frame by
    /// frame) has reached; 1.0 when none. The frame that resumes playback
    /// ramps back up from it.
    pub concealed_level: f32,
    pub stream_concealed_level: f32,
    /// A frame cut to trim latency (the first of a run), for the crossfade
    /// into the next played one; valid while `voice_cut_held`.
    pub voice_cut: [i16; FRAME_SIZE],
    pub voice_cut_stereo: [i16; STEREO_FRAME_SAMPLES],
    pub voice_cut_held: bool,
    /// The per-user volume the last played frame ended at (None before the
    /// first): a change ramps from it across the next frame.
    pub played_gain: Option<f32>,
    /// Last (muted, deafened) forwarded to the UI — used to emit the state
    /// event only when it changes rather than on every audio packet.
    pub last_reported_state: Option<(bool, bool)>,

    // Stream audio (screen-share audio) — unchanged location for now.
    pub stream_audio_decoder: Option<StereoOpusDecoder>,
    pub stream_jitter: JitterBuffer,
    pub stream_drain_time: Instant,
    /// The stream's audio is not playing (not started, or its jitter buffer
    /// went idle): the next frame into an empty ring fades in.
    pub stream_onset_pending: bool,
    /// A frame cut to catch up with the stream (the first of a run), for the
    /// crossfade into the next played one; valid while `stream_cut_held`.
    pub stream_cut: [i16; STEREO_FRAME_SAMPLES],
    pub stream_cut_held: bool,

    /// Producer into this peer's voice ring. Consumed by output callback.
    prod: HeapProd<i16>,
    cons: PeerCons,
    /// Shared with `PeerOutput`: true when `prod`/`cons` holds interleaved (L, R) stereo.
    voice_stereo: Arc<AtomicBool>,
    /// True when incoming wire packets from this peer are stereo Opus (Studio Mode).
    wire_stereo: bool,
    /// True when `prod`/`cons` currently carries interleaved stereo (wire_stereo || spatial).
    output_stereo: bool,

    /// 48kHz → output device rate (mono). None when rates already match.
    resampler: Option<SincFixedOut<f64>>,
    resamp_accum: Vec<f64>,
    /// Reusable chunk handed to the resampler — drained from
    /// resamp_accum each iteration. Persistent so the per-20ms decode
    /// path stops allocating a fresh Vec per chunk.
    resamp_scratch: Vec<f64>,
    /// The resampler's output, allocated with it (`process_into_buffer`;
    /// `process` allocated a fresh one per 10 ms chunk).
    resamp_out: Vec<Vec<f64>>,
    /// 48kHz → output device rate (stereo, lazily created for Studio Mode peers).
    resampler_stereo: Option<SincFixedOut<f64>>,
    resamp_accum_stereo: [Vec<f64>; 2],
    resamp_scratch_stereo: [Vec<f64>; 2],
    resamp_out_stereo: Vec<Vec<f64>>,
    output_rate: u32,
}

impl PeerAudio {
    pub fn new(name: String, output_rate: u32, now: Instant) -> Self {
        let rb = HeapRb::<i16>::new(PEER_RING_CAP);
        let (prod, cons) = rb.split();
        let cons = Arc::new(std::sync::Mutex::new(cons));
        let voice_stereo = Arc::new(AtomicBool::new(false));
        let resampler = if output_rate == SAMPLE_RATE {
            None
        } else {
            Some(make_sinc_resampler(SAMPLE_RATE, output_rate, 480, 1))
        };
        let resamp_out = resampler.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default();
        Self {
            name,
            decoder: OpusDecoder::new().expect("OpusDecoder::new failed"),
            stereo_decoder: None,
            spatial: PeerSpatializer::new(),
            speaking: SpeakingDetector::new(),
            last_packet_time: now,
            voice_jitter: JitterBuffer::new(),
            voice_drain_time: now,
            voice_underrun_logged: false,
            last_silent_tick: now,
            onset_pending: true,
            talkspurt_faded: false,
            concealed_level: 1.0,
            stream_concealed_level: 1.0,
            voice_cut: [0; FRAME_SIZE],
            voice_cut_stereo: [0; STEREO_FRAME_SAMPLES],
            voice_cut_held: false,
            played_gain: None,
            last_reported_state: None,
            stream_audio_decoder: None,
            stream_jitter: JitterBuffer::new(),
            stream_drain_time: now,
            stream_onset_pending: true,
            stream_cut: [0; STEREO_FRAME_SAMPLES],
            stream_cut_held: false,
            prod,
            cons,
            voice_stereo,
            wire_stereo: false,
            output_stereo: false,
            resampler,
            resamp_accum: Vec::with_capacity(1024),
            resamp_scratch: Vec::with_capacity(1024),
            resamp_out,
            resampler_stereo: None,
            resamp_accum_stereo: [Vec::new(), Vec::new()],
            resamp_scratch_stereo: [Vec::new(), Vec::new()],
            resamp_out_stereo: Vec::new(),
            output_rate,
        }
    }

    pub fn output_handle(&self) -> PeerOutput {
        PeerOutput {
            username: self.name.clone(),
            cons: Arc::clone(&self.cons),
            stereo: Arc::clone(&self.voice_stereo),
        }
    }

    pub fn is_wire_stereo(&self) -> bool {
        self.wire_stereo
    }

    /// Record whether this peer's incoming wire frames are stereo Opus
    /// (Studio Mode) and ensure the stereo decoder is allocated when needed.
    pub fn set_wire_stereo(&mut self, stereo: bool) {
        if self.wire_stereo == stereo {
            return;
        }
        self.wire_stereo = stereo;
        self.voice_cut_held = false;
        if stereo && self.stereo_decoder.is_none() {
            self.stereo_decoder = StereoOpusDecoder::new().ok();
        }
    }

    /// Switch this peer's voice output ring between mono and interleaved stereo
    /// (`wire_stereo || spatial_enabled`). Drains the ring while holding its
    /// consumer lock so the output callback never reads misaligned frames.
    pub fn set_output_stereo(&mut self, stereo: bool) {
        if self.output_stereo == stereo {
            return;
        }
        self.output_stereo = stereo;
        self.resamp_accum.clear();
        self.resamp_accum_stereo[0].clear();
        self.resamp_accum_stereo[1].clear();
        if stereo {
            if self.output_rate != SAMPLE_RATE && self.resampler_stereo.is_none() {
                let r = make_sinc_resampler(SAMPLE_RATE, self.output_rate, 480, 2);
                self.resamp_out_stereo = r.output_buffer_allocate(true);
                self.resampler_stereo = Some(r);
            }
        } else {
            self.spatial.reset();
        }
        if let Ok(mut cons) = self.cons.lock() {
            use ringbuf::traits::Consumer;
            while cons.try_pop().is_some() {}
            self.voice_stereo.store(stereo, Ordering::Release);
        } else {
            self.voice_stereo.store(stereo, Ordering::Release);
        }
        self.onset_pending = true;
    }

    /// Rebuild the resampler for a new output device sample rate and drop any
    /// pending samples. Also clears the ring so playback resumes cleanly.
    pub fn set_output_rate(&mut self, output_rate: u32) {
        if output_rate == self.output_rate {
            return;
        }
        self.output_rate = output_rate;
        self.resampler = if output_rate == SAMPLE_RATE {
            None
        } else {
            Some(make_sinc_resampler(SAMPLE_RATE, output_rate, 480, 1))
        };
        self.resamp_out = self.resampler.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default();
        self.resamp_accum.clear();
        if self.output_stereo && output_rate != SAMPLE_RATE {
            let r = make_sinc_resampler(SAMPLE_RATE, output_rate, 480, 2);
            self.resamp_out_stereo = r.output_buffer_allocate(true);
            self.resampler_stereo = Some(r);
        } else {
            self.resampler_stereo = None;
            self.resamp_out_stereo.clear();
        }
        self.resamp_accum_stereo[0].clear();
        self.resamp_accum_stereo[1].clear();
        if let Ok(mut cons) = self.cons.lock() {
            use ringbuf::traits::Consumer;
            while cons.try_pop().is_some() {}
        }
        self.onset_pending = true;
    }

    /// Samples (at the output device rate) queued in this peer's ring and not
    /// yet consumed by the output callback.
    pub fn ring_len(&self) -> usize {
        self.prod.occupied_len()
    }

    /// Output frames (at the output device rate) queued in this peer's ring.
    /// Equal to `ring_len()` for mono peers and `ring_len() / 2` for stereo peers.
    pub fn ring_frames(&self) -> usize {
        if self.output_stereo {
            self.prod.occupied_len() / 2
        } else {
            self.prod.occupied_len()
        }
    }

    /// Output device sample rate this peer's ring is filled at.
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Push a decoded 20ms mono frame (960 f32 samples at 48kHz, per-user gain
    /// already applied) through the resampler (if any) and into the peer's
    /// ring buffer. The ring is i16, so the gain-boosted signal is
    /// soft-limited here — the output mixer's limiter only sees the sum and
    /// could never undo a hard clip that already happened at this conversion.
    pub fn push_voice_frame(&mut self, pcm_f32: &[f32]) {
        use ringbuf::traits::Producer;
        if self.resampler.is_none() {
            // Direct 48kHz → i16
            for &s in pcm_f32 {
                let q = (soft_clip(s) * 32767.0) as i16;
                let _ = self.prod.try_push(q);
            }
            return;
        }

        self.resamp_accum.extend(pcm_f32.iter().map(|&s| soft_clip(s) as f64));
        let resampler = self.resampler.as_mut().unwrap();
        let mut needed = resampler.input_frames_next();
        while self.resamp_accum.len() >= needed {
            self.resamp_scratch.clear();
            self.resamp_scratch.extend(self.resamp_accum.drain(..needed));
            if let Ok((_, frames)) = resampler.process_into_buffer(&[&self.resamp_scratch], &mut self.resamp_out, None) {
                for &s in &self.resamp_out[0][..frames] {
                    let q = (s * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    let _ = self.prod.try_push(q);
                }
            }
            needed = resampler.input_frames_next();
        }
    }

    /// Push a decoded 20ms interleaved stereo frame (1920 f32 samples L,R at
    /// 48kHz, per-user gain already applied) through the stereo resampler (if
    /// any) and into this peer's voice ring buffer.
    pub fn push_stereo_voice_frame(&mut self, pcm_f32: &[f32]) {
        use ringbuf::traits::Producer;
        if self.output_rate == SAMPLE_RATE {
            for pair in pcm_f32.chunks_exact(2) {
                let ql = (soft_clip(pair[0]) * 32767.0) as i16;
                let qr = (soft_clip(pair[1]) * 32767.0) as i16;
                if self.prod.vacant_len() >= 2 {
                    let _ = self.prod.try_push(ql);
                    let _ = self.prod.try_push(qr);
                }
            }
            return;
        }
        if self.resampler_stereo.is_none() {
            let r = make_sinc_resampler(SAMPLE_RATE, self.output_rate, 480, 2);
            self.resamp_out_stereo = r.output_buffer_allocate(true);
            self.resampler_stereo = Some(r);
        }
        for pair in pcm_f32.chunks_exact(2) {
            self.resamp_accum_stereo[0].push(soft_clip(pair[0]) as f64);
            self.resamp_accum_stereo[1].push(soft_clip(pair[1]) as f64);
        }
        let resampler = self.resampler_stereo.as_mut().unwrap();
        let mut needed = resampler.input_frames_next();
        while self.resamp_accum_stereo[0].len() >= needed {
            self.resamp_scratch_stereo[0].clear();
            self.resamp_scratch_stereo[1].clear();
            self.resamp_scratch_stereo[0].extend(self.resamp_accum_stereo[0].drain(..needed));
            self.resamp_scratch_stereo[1].extend(self.resamp_accum_stereo[1].drain(..needed));
            if let Ok((_, frames)) = resampler.process_into_buffer(
                &[&self.resamp_scratch_stereo[0], &self.resamp_scratch_stereo[1]],
                &mut self.resamp_out_stereo,
                None,
            ) {
                for i in 0..frames {
                    let ql = (self.resamp_out_stereo[0][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    let qr = (self.resamp_out_stereo[1][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    if self.prod.vacant_len() >= 2 {
                        let _ = self.prod.try_push(ql);
                        let _ = self.prod.try_push(qr);
                    }
                }
            }
            needed = resampler.input_frames_next();
        }
    }

    /// The talkspurt ended: push whatever is still inside the resampler's
    /// input accumulator through to the ring (zero-padded) so the tail is
    /// played out completely now, instead of being glued onto the front of
    /// the next talkspurt ten milliseconds of stale audio later.
    pub fn flush_tail(&mut self) {
        use ringbuf::traits::Producer;
        if self.output_stereo {
            let Some(resampler) = self.resampler_stereo.as_mut() else { return };
            if self.resamp_accum_stereo[0].is_empty() { return; }
            let needed = resampler.input_frames_next();
            self.resamp_accum_stereo[0].resize(needed, 0.0);
            self.resamp_accum_stereo[1].resize(needed, 0.0);
            self.resamp_scratch_stereo[0].clear();
            self.resamp_scratch_stereo[1].clear();
            self.resamp_scratch_stereo[0].extend(self.resamp_accum_stereo[0].drain(..));
            self.resamp_scratch_stereo[1].extend(self.resamp_accum_stereo[1].drain(..));
            if let Ok((_, frames)) = resampler.process_into_buffer(
                &[&self.resamp_scratch_stereo[0], &self.resamp_scratch_stereo[1]],
                &mut self.resamp_out_stereo,
                None,
            ) {
                for i in 0..frames {
                    let ql = (self.resamp_out_stereo[0][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    let qr = (self.resamp_out_stereo[1][i] * 32768.0).clamp(-32768.0, 32767.0) as i16;
                    if self.prod.vacant_len() >= 2 {
                        let _ = self.prod.try_push(ql);
                        let _ = self.prod.try_push(qr);
                    }
                }
            }
            return;
        }
        let Some(resampler) = self.resampler.as_mut() else { return };
        if self.resamp_accum.is_empty() { return; }
        let needed = resampler.input_frames_next();
        self.resamp_accum.resize(needed, 0.0);
        self.resamp_scratch.clear();
        self.resamp_scratch.extend(self.resamp_accum.drain(..));
        if let Ok((_, frames)) = resampler.process_into_buffer(&[&self.resamp_scratch], &mut self.resamp_out, None) {
            for &s in &self.resamp_out[0][..frames] {
                let q = (s * 32768.0).clamp(-32768.0, 32767.0) as i16;
                let _ = self.prod.try_push(q);
            }
        }
    }

    /// Drop any queued-but-not-yet-played samples (a device hot-swap: the
    /// old stream has faded out). Playback starts over on the new stream, so
    /// the next frame pushed fades in like a talkspurt's first: the peer may
    /// be mid-word, and a frame at full level out of silence is a click.
    pub fn drain_ring(&mut self) {
        use ringbuf::traits::Consumer;
        if let Ok(mut cons) = self.cons.lock() {
            while cons.try_pop().is_some() {}
        }
        self.resamp_accum.clear();
        self.resamp_accum_stereo[0].clear();
        self.resamp_accum_stereo[1].clear();
        self.onset_pending = true;
    }
}
