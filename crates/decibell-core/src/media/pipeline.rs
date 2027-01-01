use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ringbuf::{HeapRb, traits::{Consumer, Producer, Split, Observer}};
use rubato::Resampler;

use super::aec_reference::{AecCx, AecWant, EchoReference, Restart};
use super::audio_device::{
    make_sinc_resampler, build_input_stream_with_mode, build_output_stream,
    build_stream_output_stream, OutputHandle, OutputPullStats, PeerList, DEVICE_BUFFER_MS,
};
use super::cue;
use super::soundboard;
use super::jitter::Frame;
use super::media_socket::MediaSocket;
use super::debug_dump::AudioDump;
use super::codec::{
    OpusEncoder, StereoOpusEncoder, FRAME_SIZE, MAX_OPUS_FRAME_SIZE,
    SAMPLE_RATE, STEREO_FRAME_SAMPLES, STEREO_FRAME_SIZE,
};
use super::peer::{LayoutStep, PeerAudio, PeerOutput};
use arc_swap::ArcSwap;
use super::packet::{
    UdpAudioPacket, AUDIO_HEADER_SIZE, MAX_PAYLOAD_SIZE, PACKET_TYPE_AUDIO, PACKET_TYPE_PING,
    PACKET_TYPE_STREAM_AUDIO, PACKET_TYPE_WHISPER_AUDIO, SENDER_ID_SIZE,
};
#[cfg(not(unix))]
use super::udp_recv::{self, Ready};
#[cfg(not(target_os = "linux"))]
use super::udp_recv::READ_GUARD;
use super::udp_recv::{is_oversized, RecvErrors, Waker, RECV_BUF_SIZE};
use super::speaking::SpeakingDetector;
use super::voice_gate::{Gate as VoiceGate, WhisperRoute};
use super::capture_chain::{
    self, CaptureChain, ClipDetector, MutedSpeechDetector, StereoCaptureChain, StereoTxGate, TxGate,
};
use super::secondary_input::{mix_frames_i16, SecondaryInput};

// ── Control / Event messages ──────────────────────────────────────────────────

pub enum ControlMessage {
    /// The microphone's mute and deafen as the core's record has them
    /// (`mic_state::MicState`): adopted as they are.
    SetMic { muted: bool, deafened: bool },
    SetVoiceThreshold(f32), // dB threshold (-60 to 0); below this, send silence
    /// Live Opus bitrate change in bps (admin edited the channel's
    /// bitrate mid-call). Applies from the next encoded frame.
    SetVoiceBitrate(i32),
    SetStreamVolume(f32),   // 0.0 to 1.0 — viewer-side stream audio volume
    SetStreamStereo(bool),  // true = preserve L/R stereo in stream audio
    SetUserVolume(String, f32), // username, linear gain (dB-converted on frontend)
    SetInputDevice(Option<String>),  // None = system default
    /// (enabled, device_name) — when enabled, mix a secondary input device into voice
    SetSecondaryInput(bool, Option<String>),
    /// Change the secondary input device (effective when secondary input is enabled)
    SetSecondaryInputDevice(Option<String>),
    /// Software gain for the secondary input device (0.0..=2.0)
    SetSecondaryInputVolume(f32),
    /// Toggle voice processing (HPF/NS/AGC) on the secondary input
    SetSecondaryInputProcessing(bool),
    SetOutputDevice(Option<String>), // None = system default
    /// (enabled, device_name) — when enabled, stream audio goes to a separate output device
    SetSeparateStreamOutput(bool, Option<String>),
    /// Change the stream output device (only effective when separate stream output is on)
    SetStreamOutputDevice(Option<String>),
    /// Voice processing toggles (AEC, NS, AGC)
    SetAecEnabled(bool),
    /// 0=off, 1=light(6dB), 2=moderate(12dB), 3=aggressive(18dB), 4=very aggressive(21dB)
    SetNoiseSuppressionLevel(u8),
    SetAgcEnabled(bool),
    SetAutoSensitivity(bool),
    /// Music / Studio Mode: unprocessed full-range stereo voice (Opus Audio, complexity 10, no DTX).
    SetStudioMode(bool),
    /// Binaural 2D Spatial Audio toggle and per-peer 2D coordinates `(x, y)` in unit disc.
    SetSpatialAudioEnabled(bool),
    /// "Ignore spatial position for Studio Mode" (a6): on = Studio senders play as sent.
    SetSpatialIgnoreStudioMode(bool),
    SetUserSpatialPosition(String, f32, f32),
    SetInputVolume(f32),
    SetOutputVolume(f32),
    SetStreamDucking(bool, u8),
    /// In-voice "Hear myself" local loopback of the post-processing microphone frame.
    SetMicLoopback(bool),
    /// The OS default capture / render device for the given role became a
    /// different device (default_device_watch.rs). Followed only by streams
    /// configured for that role ("Default" or "Default (Communications)").
    /// Never sent on Linux, where PipeWire / PulseAudio follow by themselves.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    DefaultInputChanged(super::default_device_watch::DefaultRole),
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    DefaultOutputChanged(super::default_device_watch::DefaultRole),
    Shutdown,
}

pub enum VoiceEvent {
    SpeakingChanged(String, bool),
    /// Participant started or stopped whispering (us, or a peer whispering to us).
    WhisperingChanged(String, bool),
    /// Speech detected locally while mic is muted (and not deafened).
    MutedSpeaking(bool),
    UserStateChanged(String, bool, bool), // username, muted, deafened
    /// Local microphone input level in dB + clipping flag (emitted ~every 60ms for the UI meter).
    InputLevel(f32, bool),
    PingMeasured(u32),
    /// Periodic connection health snapshot for the user-panel telemetry
    /// popover. Emitted every 2s with the latest RTT and the audio packet
    /// loss percentage over the last sample window. latency_ms is None
    /// until the first PING reply lands.
    ConnectionStats { latency_ms: Option<u32>, packet_loss_pct: f32 },
    KeyframeRequested,
    /// Music / Studio Mode as the engine runs it (the setting asks; a stereo
    /// encoder that can't be made leaves it off: audit 2, C-23).
    StudioMode(bool),
    /// A remote peer started or stopped sending in Music / Studio Mode (stereo),
    /// reported on change and cleared if the peer is dropped as stale (a6).
    PeerStudioMode(String, bool),
    Error(String),
}

/// Bound on frames decoded per peer per tick (a cold-start prime or a
/// post-stall catch-up); keeps one tick short even with many peers.
const MAX_FRAMES_PER_TICK: usize = 8;
/// Decoded frames queued per peer for the AEC render reference.
/// Estimate the system capture + output buffer latency (ms) passed to AEC3's
/// `set_audio_buffer_delay`. Gives the delay estimator an accurate starting
/// window instead of searching blind.
pub(crate) fn estimate_aec_delay_ms(
    out_pull_frames: usize,
    out_rate: u32,
    cap_pull_frames: usize,
    cap_rate: u32,
    cap_ring_samples: usize,
) -> i32 {
    let out_ms = if out_pull_frames > 0 && out_rate > 0 {
        (out_pull_frames as u64 * 1000 / out_rate as u64).max(5)
    } else {
        DEVICE_BUFFER_MS as u64
    };
    let cap_ms = if cap_pull_frames > 0 && cap_rate > 0 {
        (cap_pull_frames as u64 * 1000 / cap_rate as u64).max(5)
    } else {
        DEVICE_BUFFER_MS as u64
    };
    let ring_ms = if cap_rate > 0 {
        (cap_ring_samples as u64 * 1000 / cap_rate as u64).min(60)
    } else {
        0
    };
    (out_ms + cap_ms + ring_ms).clamp(10, 250) as i32
}

/// Adapts Opus `OPUS_SET_PACKET_LOSS_PERC` (`1..=20%`) from observed link loss
/// (RX jitter PLC ratio + missed periodic UDP PING echoes).
///
/// Fast attack when loss spikes so in-band LBRR FEC engages immediately; slow
/// decay once the connection cleans up so bursty Wi-Fi doesn't flap FEC on/off.
pub(crate) struct AdaptiveFec {
    smoothed_pct: f32,
    current_perc: u8,
}

impl AdaptiveFec {
    pub const MIN_PERC: u8 = 1;
    pub const MAX_PERC: u8 = 20;
    pub const INITIAL_PERC: u8 = 2;

    pub fn new() -> Self {
        Self {
            smoothed_pct: Self::INITIAL_PERC as f32,
            current_perc: Self::INITIAL_PERC,
        }
    }

    /// Feed one stats window. `rx_loss_pct` is `Some(0.0..=100.0)` when remote
    /// voice frames were decoded/concealed in the window, or `None` when idle.
    /// `ping_missed` is true if a periodic PING went unanswered in the window.
    /// Returns `Some(new_perc)` only when the integer encoder setting changed.
    pub fn update(&mut self, rx_loss_pct: Option<f32>, ping_missed: bool) -> Option<u8> {
        let obs = if ping_missed {
            rx_loss_pct.unwrap_or(0.0).max(10.0)
        } else if let Some(loss) = rx_loss_pct {
            loss.clamp(0.0, 100.0)
        } else {
            // No remote audio & PINGs healthy: gently settle toward baseline.
            Self::INITIAL_PERC as f32
        };

        let alpha = if obs > self.smoothed_pct { 0.65 } else { 0.25 };
        self.smoothed_pct += (obs - self.smoothed_pct) * alpha;

        let target = if self.smoothed_pct < 0.5 {
            Self::MIN_PERC
        } else {
            ((self.smoothed_pct * 1.25 + 1.0).round() as u8).clamp(Self::MIN_PERC, Self::MAX_PERC)
        };
        if target != self.current_perc {
            self.current_perc = target;
            Some(target)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn current(&self) -> u8 {
        self.current_perc
    }
}

// Flags byte prepended to audio payload
pub(crate) const FLAG_MUTED: u8 = 0x01;
pub(crate) const FLAG_DEAFENED: u8 = 0x02;
/// This frame carries no voice: a gate-closed tail frame or a keepalive.
/// Receivers use it to tell "the sender paused" from "a packet is late", and
/// to keep keepalive cadence out of their jitter estimate. Older clients
/// ignore the bit (they only test the two above) — wire-compatible.
pub const FLAG_SILENCE: u8 = 0x04;
/// Voice frame is encoded as stereo Opus (Music / Studio Mode).
pub const FLAG_STEREO: u8 = 0x08;
/// Sender opted out of having their voice included in other people's clips.
/// Receivers skip buffering and retroactively purge this speaker from their clip buffer.
pub const FLAG_NO_CLIP: u8 = 0x10;
/// Internal playout flag stamped by the receiver from the authenticated packet type
/// (`WHISPER_AUDIO` / `WHISPER_AUDIO_SEALED`) so the jitter buffer drain drives the
/// purple whisper ring in lockstep with audio playout. Never trusted from the wire flags byte.
pub const FLAG_WHISPER: u8 = 0x20;

#[inline]
fn no_clip_flag() -> u8 {
    if super::clip::suppress_my_voice_in_others_clips() {
        FLAG_NO_CLIP
    } else {
        0
    }
}

/// The largest Opus frame a sealed voice packet holds: the payload less the
/// seal (epoch, counter, tag) and the flags byte. The encoders' buffer allows
/// 1,199 bytes, so a frame of 1,172 to 1,199 bytes can't be sent in a channel
/// session. Measured (`studio_size_tests.rs`, audit 2 C-24): Studio Mode at
/// 320 kbps on white noise and dense multitones peaks near 1,000 bytes, so the
/// encoders are not bounded (a bound moves libopus's rate control for every
/// frame); a frame that doesn't fit is counted and logged
/// ([`OversizeDrops`]).
pub const MAX_SEALED_OPUS_FRAME_SIZE: usize =
    MAX_PAYLOAD_SIZE - crate::media::frame_crypto::AUDIO_SEAL_OVERHEAD - 1;

/// Voice frames dropped for being too large for their packet: counted, and
/// logged at most once every 10 s with the count and the largest (nothing is
/// formatted or allocated per frame; they used to be dropped without a word
/// in a channel session).
pub(crate) struct OversizeDrops {
    dropped: u64,
    largest: usize,
    logged_at: Option<Instant>,
}

impl OversizeDrops {
    pub(crate) const LOG_EVERY: Duration = Duration::from_secs(10);

    pub(crate) fn new() -> Self {
        OversizeDrops { dropped: 0, largest: 0, logged_at: None }
    }

    /// A frame of `bytes` (flags and Opus) didn't fit. True when it was logged.
    pub(crate) fn note(&mut self, bytes: usize, sealed: bool, now: Instant) -> bool {
        self.dropped += 1;
        self.largest = self.largest.max(bytes);
        if self.logged_at.is_some_and(|at| now.duration_since(at) < Self::LOG_EVERY) {
            return false;
        }
        self.logged_at = Some(now);
        log::warn!(
            "[pipeline] dropped {} oversize voice frame(s) so far, the largest {} B ({} holds {} B of Opus)",
            self.dropped,
            self.largest,
            if sealed { "a sealed packet" } else { "a packet" },
            if sealed { MAX_SEALED_OPUS_FRAME_SIZE } else { MAX_OPUS_FRAME_SIZE }
        );
        true
    }

    #[cfg(test)]
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// The flagged frame is too large for the packet it goes in: the payload
/// cap, less the seal in a channel session.
#[inline]
pub(crate) fn frame_oversize(flagged_len: usize, sealed: bool) -> bool {
    let seal = if sealed { crate::media::frame_crypto::AUDIO_SEAL_OVERHEAD } else { 0 };
    flagged_len + seal > MAX_PAYLOAD_SIZE
}

/// The frame that ends a talkspurt on the wire before the capture changes
/// under it (another input device, or Studio Mode switched mid-word):
/// encoded silence, silence-flagged, in the format the listeners are decoding
/// (`stereo`: Studio Mode's encoder, with FLAG_STEREO). The flag makes a
/// listener fade out the last voice frame it holds; the new capture's first
/// frame then opens a new talkspurt, faded in. The flagged payload goes into
/// `out`; its length is returned.
pub(crate) fn talkspurt_end_frame(
    mono: &OpusEncoder,
    stereo: Option<&StereoOpusEncoder>,
    muted: bool,
    deafened: bool,
    out: &mut [u8; MAX_OPUS_FRAME_SIZE + 1],
) -> Option<usize> {
    let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
    let (len, format) = match stereo {
        Some(se) => (se.encode_silence(&mut opus_out).ok()?, FLAG_STEREO),
        None => (mono.encode_silence(&mut opus_out).ok()?, 0),
    };
    out[0] = format
        | FLAG_SILENCE
        | if muted { FLAG_MUTED } else { 0 }
        | if deafened { FLAG_DEAFENED } else { 0 }
        | no_clip_flag();
    out[1..1 + len].copy_from_slice(&opus_out[..len]);
    Some(1 + len)
}

/// What a Studio Mode switch changes in the talker's sending (`studio_switch`).
pub(crate) struct StudioSend<'a> {
    pub studio_mode: &'a mut bool,
    pub tx_gate: &'a mut TxGate,
    pub stereo_tx_gate: &'a mut StereoTxGate,
    pub encoder: &'a OpusEncoder,
    pub stereo_encoder: &'a mut Option<StereoOpusEncoder>,
    pub muted: bool,
    pub deafened: bool,
    /// The capture ring and the two chains that frame it.
    pub capture_cons: &'a std::sync::Mutex<ringbuf::HeapCons<i16>>,
    pub chain: &'a mut CaptureChain,
    pub stereo_chain: &'a mut StereoCaptureChain,
}

/// The loop's `SetStudioMode`, all but the devices (audit 2, C-21): switched
/// to `enabled` (`new_encoder`: Studio Mode's, made by the caller; without it
/// the switch on doesn't happen and the session stays as it is, C-23). Mid-word,
/// the talkspurt ends on the wire in the format the listeners are decoding
/// (`send` gets the closing frame, flags byte first) before the capture is
/// closed (`close_capture`: the caller drops its stream); both gates start
/// over, what the capture had buffered is dropped, and the encoder the new
/// format needs is put in place. True when the mode changed: the caller then
/// reopens the capture in the new format and the echo reference.
pub(crate) fn studio_switch(
    enabled: bool,
    new_encoder: Option<StereoOpusEncoder>,
    tx: StudioSend<'_>,
    send: &mut dyn FnMut(&[u8]),
    close_capture: &mut dyn FnMut(),
) -> bool {
    if enabled == *tx.studio_mode || (enabled && new_encoder.is_none()) {
        return false;
    }
    let sending = if *tx.studio_mode { tx.stereo_tx_gate.cut() } else { tx.tx_gate.cut() };
    if sending {
        let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
        let stereo = tx.stereo_encoder.as_ref().filter(|_| *tx.studio_mode);
        if let Some(len) = talkspurt_end_frame(tx.encoder, stereo, tx.muted, tx.deafened, &mut flagged) {
            send(&flagged[..len]);
        }
    }
    *tx.studio_mode = enabled;
    tx.tx_gate.cut();
    tx.stereo_tx_gate.reset();
    close_capture();
    {
        let mut g = tx.capture_cons.lock().unwrap();
        while g.try_pop().is_some() {}
    }
    tx.chain.clear_capture();
    tx.stereo_chain.clear_capture();
    *tx.stereo_encoder = if enabled { new_encoder } else { None };
    true
}

/// The main output was replaced (or first built, or lost): interface sounds
/// go to the new one's mix. `old` is the replaced output's bus; with no new
/// output they play on a stream of their own again.
fn main_output_changed(
    old_cues: Option<Arc<cue::CueBus>>,
    old_sb: Option<Arc<soundboard::SoundboardBus>>,
    new: &Option<OutputHandle>,
) {
    match new.as_ref().and_then(|o| o.cues.as_ref()) {
        Some(bus) => cue::register_live(bus),
        None => {
            if let Some(old) = &old_cues {
                cue::retire_live(old);
            }
        }
    }
    match new.as_ref().and_then(|o| o.soundboard.as_ref()) {
        Some(bus) => soundboard::register_live(bus),
        None => {
            if let Some(old) = &old_sb {
                soundboard::retire_live(old);
            }
        }
    }
}

/// The level a playback ring is kept above: the device's observed
/// per-callback pull plus one loop tick of margin; until a pull has been
/// observed (`pull_frames` 0) assume 20 ms.
pub(crate) fn low_water_samples(pull_frames: usize, rate: u32, channels: usize) -> usize {
    let pull = if pull_frames > 0 { pull_frames } else { (rate / 50) as usize };
    (pull + (rate / 100) as usize) * channels
}

/// Frames a cold start must hold beyond the jitter target so that, once the
/// ring is primed, the jitter buffer still holds `target`. The ring sits
/// anywhere in [low_water - pull, low_water + frame) between ticks, so budget
/// its top of range: low_water plus one frame.
pub(crate) fn prime_frames(low_water: usize, rate: u32, channels: usize) -> usize {
    let frame = ((FRAME_SIZE as u64 * rate as u64 / SAMPLE_RATE as u64) as usize * channels).max(1);
    (low_water + frame - 1) / frame + 1
}

/// A new output stream replaced the one `pull_frames` was observed on: the
/// estimate starts over, as for a fresh session (20 ms assumed until this
/// stream's own pull is observed, its first priming pull not counted). The
/// old device's figure is wrong for the new one in either direction: too
/// small starves the ring (zeros spliced into speech until the next 2 s
/// look), too large holds latency.
pub(crate) fn output_device_changed(pull_frames: &mut usize, stats: &super::audio_device::OutputPullStats) {
    *pull_frames = 0;
    stats.reset();
}

/// An output stream on its way out (the user picked another device).
pub(crate) struct Retiring {
    out: OutputHandle,
    since: Instant,
}

/// Take `out` out of use without a click: its callback fades to silence
/// over 5 ms (this waits for that: one or two callbacks, so the caller can
/// then empty the rings the callback was reading; 60 ms at most, for a device
/// whose callback has stopped), and the stream stays open, playing silence,
/// until `reap_retired` closes it. Closing a stream drops what the device
/// still had buffered, which used to cut the wave wherever it was.
pub(crate) fn retire_output(out: OutputHandle, retiring: &mut Vec<Retiring>) {
    out.ctl.fade_out_and_wait(0, Duration::from_millis(60));
    retiring.push(Retiring { out, since: Instant::now() });
}

/// Close the retired streams whose device has been handed its buffer's worth
/// of silence since the fade (so the fade itself was played), or that have
/// had half a second (a dead device). Called every tick; nothing waits.
pub(crate) fn reap_retired(retiring: &mut Vec<Retiring>) {
    if retiring.is_empty() {
        return;
    }
    retiring.retain(|r| r.out.ctl.silent_ms() < DEVICE_BUFFER_MS && r.since.elapsed() < Duration::from_millis(500));
}

// Per-peer state lives in `media::peer::PeerAudio`. Voice mixing happens in
// the output audio callback which pulls from each peer's ring buffer.

// ── Main blocking pipeline entry-point ───────────────────────────────────────

/// Runs the audio pipeline on the calling thread (should be a dedicated OS thread).
/// The socket must already be connected to the server (bind + connect done by caller).
/// Video packets are forwarded to `video_packet_tx` for processing on a separate thread,
/// keeping the audio loop fast and preventing video reassembly from causing audio choppiness.
pub fn run_audio_pipeline(
    socket: Arc<MediaSocket>,
    sender_id: String,
    voice_bitrate_bps: i32,
    initial_input_device: Option<String>,
    initial_output_device: Option<String>,
    initial_studio_mode: bool,
    control_rx: std::sync::mpsc::Receiver<ControlMessage>,
    event_tx: std::sync::mpsc::Sender<VoiceEvent>,
    ring: Option<crate::media::frame_crypto::SharedKeyRing>,
) {
    use crate::media::frame_crypto::{
        self, Kind, PACKET_TYPE_AUDIO_SEALED, PACKET_TYPE_WHISPER_AUDIO_SEALED,
    };
    #[cfg(target_os = "macos")]
    super::macos_qos::set_thread_qos_user_interactive();
    // Community channel (ring present): every voice frame is sealed under
    // the MLS epoch keys and plaintext audio from others is ignored. Until
    // the group's first epoch is ready nothing is sent at all — the sealer
    // returns None and the frame is skipped.
    let voice_sealer = frame_crypto::AudioSealer::new(Kind::Voice);
    let whisper_sealer = frame_crypto::AudioSealer::new(Kind::Whisper);
    let make_audio_packet = |sequence: u16, flagged: &[u8]| -> Option<UdpAudioPacket> {
        match &ring {
            Some(r) => {
                let sealed = voice_sealer.seal(&r.load(), sequence, flagged)?;
                UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, &sender_id, sequence, &sealed)
            }
            None => UdpAudioPacket::new_audio(&sender_id, sequence, flagged),
        }
    };
    let make_whisper_packet = |sequence: u16, flagged: &[u8]| -> Option<UdpAudioPacket> {
        match &ring {
            Some(r) => {
                let sealed = whisper_sealer.seal(&r.load(), sequence, flagged)?;
                UdpAudioPacket::new_typed(PACKET_TYPE_WHISPER_AUDIO_SEALED, &sender_id, sequence, &sealed)
            }
            None => UdpAudioPacket::new_typed(PACKET_TYPE_WHISPER_AUDIO, &sender_id, sequence, flagged),
        }
    };
    // Socket timeout is set by the dedicated recv thread — not needed here.
    // The audio loop uses channel-based recv (non-blocking try_recv).

    // ── Opus encoder ──────────────────────────────────────────────────────────
    let mut current_voice_bitrate_bps = voice_bitrate_bps;
    let mut current_fec_perc: u8 = 2;
    let mut encoder = match OpusEncoder::new(voice_bitrate_bps) {
        Ok(e) => e,
        Err(e) => {
            let _ = event_tx.send(VoiceEvent::Error(format!(
                "Opus encoder init failed: {}",
                e
            )));
            return;
        }
    };
    // Music / Studio Mode as saved, read before the microphone opens so it
    // opens once, in the format it will run in (audit 2, C-22: it opened mono,
    // then the client's settings reopened it in stereo a moment later). The
    // stereo encoder first: if it can't be made, the session runs mono.
    let mut stereo_encoder: Option<StereoOpusEncoder> = if initial_studio_mode {
        match StereoOpusEncoder::new_studio(voice_bitrate_bps) {
            Ok(se) => Some(se),
            Err(e) => {
                log::error!("[pipeline] Failed to init studio stereo Opus encoder: {}", e);
                None
            }
        }
    } else {
        None
    };
    let mut studio_mode = stereo_encoder.is_some();
    let _ = event_tx.send(VoiceEvent::StudioMode(studio_mode));

    // ── CPAL host + devices ───────────────────────────────────────────────────
    let host = cpal::default_host();

    // ── Lock-free ring buffers ──────────────────────────────────────────────
    // SPSC ring buffers eliminate try_lock failures that caused silence pops.
    const BUF_CAP: usize = FRAME_SIZE * 48; // ~1s at 48kHz

    let capture_rb = HeapRb::<i16>::new(BUF_CAP * 2);
    let (capture_prod, capture_cons) = capture_rb.split();
    let capture_prod = Arc::new(std::sync::Mutex::new(capture_prod));
    let capture_cons = Arc::new(std::sync::Mutex::new(capture_cons));

    // Per-peer voice rings live in each PeerAudio. The output callback reads
    // this atomically-swappable snapshot of current peers' consumers.
    let peers: PeerList = Arc::new(ArcSwap::from_pointee(Vec::new()));

    let stream_rb = HeapRb::<f32>::new(BUF_CAP);
    let (stream_prod, stream_cons) = stream_rb.split();
    let stream_prod = Arc::new(std::sync::Mutex::new(stream_prod));
    let stream_cons = Arc::new(std::sync::Mutex::new(stream_cons));

    // ── AEC render reference ring buffer ─────────────────────────────────────
    // Post-mixer mono f32 tapped straight from the main output callback at the
    // output device's native sample rate; resampled (if != 48 kHz) and fed into
    // VoipAec3::handle_render_frame() before capture processing.
    let render_ref_rb = HeapRb::<f32>::new(BUF_CAP * 2);
    let (render_ref_prod, render_ref_cons) = render_ref_rb.split();
    let render_ref_prod = Arc::new(std::sync::Mutex::new(render_ref_prod));
    let render_ref_cons = Arc::new(std::sync::Mutex::new(render_ref_cons));

    // The user's device selections (None = the system default, or
    // DEFAULT_COMMUNICATIONS_DEVICE on Windows), kept so a default-device
    // change only moves what follows that role, and so rebuilding the voice
    // output keeps the chosen device.
    let mut input_device_name = super::audio_device::normalize_device_name(initial_input_device.clone());
    let mut output_device_name = super::audio_device::normalize_device_name(initial_output_device.clone());

    // ── Build output stream first (we need its sample rate for input matching) ─
    let stream_stereo = Arc::new(std::sync::atomic::AtomicBool::new(true));

    // Per-output-stream pull telemetry (see OutputPullStats). `main_pull`
    // serves the voice (or voice+stream) output and carries the post-mixer AEC
    // render tap; `stream_pull` serves the separate stream-audio output.
    // Opt-in raw audio capture (DECIBELL_AUDIO_DUMP=dir). The output tap is
    // an SPSC ring the callback pushes the device mix into; drained to the
    // WAV file from this thread each tick.
    let mut audio_dump = AudioDump::from_env();
    let (mut tap_cons, tap_prod) = if audio_dump.is_some() {
        let rb = HeapRb::<i16>::new(BUF_CAP * 4);
        let (p, c) = rb.split();
        (Some(c), Some(Arc::new(std::sync::Mutex::new(p))))
    } else {
        (None, None)
    };
    let main_pull = Arc::new(OutputPullStats::with_aec_render(tap_prod, Some(Arc::clone(&render_ref_prod))));
    let stream_pull = Arc::new(OutputPullStats::new(None));

    let (mut output_stream, mut output_sample_rate) = match build_output_stream(
        &host,
        initial_output_device.as_deref(),
        Arc::clone(&peers),
        Some((Arc::clone(&stream_cons), Arc::clone(&stream_stereo))),
        Arc::clone(&main_pull),
        &event_tx,
    ) {
        Some(out) => {
            let rate = out.rate;
            (Some(out), rate)
        }
        None => {
            // Stay alive in a degraded "no output" state instead of
            // killing the pipeline thread. The user might still be
            // able to recover by picking a device from Settings →
            // Audio, which sends a SetOutputDevice ControlMessage —
            // but only if we're still here to receive it. Without
            // this, the engine becomes a zombie holding a control_tx
            // whose receiver was dropped, and the device picker has
            // no effect (silently swallowed SendError). Output stays
            // None; control loop runs; hot-swap to a real device on
            // user action is identical to any other SetOutputDevice
            // flow.
            let _ = event_tx.send(VoiceEvent::Error(
                "No audio output device — pick one in Settings → Audio".to_string(),
            ));
            (None, SAMPLE_RATE)
        }
    };
    // Interface sounds play in this output's mix while it is live (cue.rs).
    main_output_changed(None, None, &output_stream);
    #[cfg(target_os = "macos")]
    let mut _audio_workgroup = output_stream
        .as_ref()
        .and_then(|out| super::macos_qos::AudioWorkgroupGuard::join_device(out.audio_device_id));

    // ── Build input (capture) stream ──────────────────────────────────────────
    let capture_pull_frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (mut input_stream_opt, mut input_sample_rate): (Option<cpal::Stream>, u32) = match build_input_stream_with_mode(
        &host,
        initial_input_device.as_deref(),
        Arc::clone(&capture_prod),
        None,
        Some(Arc::clone(&capture_pull_frames)),
        studio_mode,
    ) {
        Some((s, rate)) => (Some(s), rate),
        None => {
            let _ = event_tx.send(VoiceEvent::Error(
                "No microphone found — running in listen-only mode".to_string(),
            ));
            (None, SAMPLE_RATE)
        }
    };

    // ── Capture chain (all DSP off the audio callback threads) ────────────────
    // input_device_rate → 48kHz, 20 ms frames, AEC / AGC / noise suppression.
    let mut chain = CaptureChain::new(input_sample_rate);
    let mut aec_render_rate: u32 = output_sample_rate;
    chain.set_render_rate(aec_render_rate);
    // System-wide speaker loopback (PipeWire sink monitor on Linux, WASAPI
    // loopback on Windows), started on demand while AEC is enabled so AEC3
    // cancels games, browser video, and music too. Falls back automatically to
    // `OutputMix`'s in-app `render_ref_cons` tap if unavailable.
    // When two distinct output devices are active (e.g. headset voice + desk
    // speaker music/games/stream), a secondary loopback + cascaded AEC3 stage
    // cancels the second output with its own independent delay estimator.
    // Planned and started off this thread, which refills the playback rings
    // (aec_reference.rs: the OS lookup on a helper, joins on their own threads).
    let mut aec = EchoReference::new();

    // Voice resampling is per-peer now — each PeerAudio owns its own resampler
    // to output_sample_rate. Updated on device hot-swap via set_output_rate().

    // Playback stream: 48kHz → output_device_rate (stereo)
    let mut stream_out = StreamOut::new(output_sample_rate);

    // Separate stream output (None = disabled, stream mixed into main output)
    let mut stream_output: Option<OutputHandle> = None;
    // Streams switched away from, fading out before they are closed.
    let mut retiring: Vec<Retiring> = Vec::new();
    let mut separate_stream_enabled = false;
    let mut stream_output_device_name: Option<String> = None;
    // When separate stream output is enabled, stream audio may play on a device
    // with a different sample rate than the voice output. Track it separately.
    let mut stream_output_sample_rate: u32 = output_sample_rate;

    // ── Local state ───────────────────────────────────────────────────────────
    let mut muted = false;
    let mut deafened = false;
    let mut voice_threshold_db: f32 = -50.0; // dB threshold; below this, send silence
    let mut auto_sensitivity = false;
    let mut spatial_audio_enabled = false;
    let mut spatial_ignore_studio = SPATIAL_IGNORE_STUDIO_DEFAULT;
    let mut spatial_positions: HashMap<String, [f32; 2]> = HashMap::new();
    let mut output_volume: f32 = 1.0; // 0.0–2.0 master voice output volume
    let mut stream_volume: f32 = 1.0; // 0.0–1.0 viewer-side stream audio volume
    let mut stream_ducker = StreamDucker::new();
    let mut mic_loopback: Option<super::mic_test::LoopbackOut> = None;
    let mut user_volumes: HashMap<String, f32> = HashMap::new(); // media id (uid) → linear gain

    // The transmit gate (hysteresis, hang, fade tail, pre-roll): capture_chain.rs.
    let mut tx_gate = TxGate::new();
    let mut stereo_chain = StereoCaptureChain::new(input_sample_rate, 1.0);
    let mut stereo_tx_gate = StereoTxGate::new();
    let mut secondary_input = SecondaryInput::new(1.0, false, studio_mode, 0, false);
    let mut clip_detector = ClipDetector::new();
    let mut muted_speech = MutedSpeechDetector::new();

    let mut sequence: u16 = 0;
    let mut oversize = OversizeDrops::new();
    // Silence-transmission keepalive. When we are not actively transmitting
    // voice (muted, VAD gate closed, or no microphone) we drop from 50 pps to
    // one packet per KEEPALIVE_INTERVAL — just enough to keep the server's UDP
    // endpoint mapping for us alive and the NAT binding open, without flooding
    // the relay with silent packets every listener discards. See the send block.
    let mut last_voice_send = Instant::now();
    const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);
    let mut local_speaking = SpeakingDetector::new();
    let mut local_whispering = false;
    let mut input_level_counter: u32 = 0; // throttle InputLevel events (~every 3 frames = 60ms)
    // Keyed by the 32-byte sender id off the wire (no String per packet);
    // each PeerAudio carries its id as text (`name`) for events and volumes.
    let mut remote_peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
    let self_key = peer_key(&sender_id);

    // Rebuilds the ArcSwap peer-list snapshot handed to the output callback.
    // Call after any peer insert/remove.
    fn refresh_peer_list(peers: &PeerList, remote_peers: &HashMap<PeerKey, PeerAudio>) {
        let snapshot: Vec<PeerOutput> = remote_peers.values().map(|p| p.output_handle()).collect();
        peers.store(Arc::new(snapshot));
    }


    // The first PING goes out at once: on the community relay it is what
    // binds our voice endpoint (the relay answers an unbound source with a
    // bind challenge that MediaSocket echoes — review S11), so a listener
    // starts hearing the channel one round trip after joining. Until the
    // first echo comes back (proof we're bound) it repeats every 500 ms, so
    // a lost challenge costs half a second rather than a full interval.
    let mut last_ping_time: Option<Instant> = None;
    let ping_interval = Duration::from_secs(3);
    const PING_INTERVAL_UNANSWERED: Duration = Duration::from_millis(500);
    let mut ping_awaiting_reply = false;
    let mut ping_missed_since_stats = false;

    // Connection-stats emission (powers the user-panel telemetry popover) and
    // adaptive Opus in-band FEC controller. Sampled every 2s so the graph has
    // reasonable temporal resolution without flooding the IPC channel.
    let mut last_stats_time = Instant::now();
    let stats_interval = Duration::from_secs(2);
    let mut last_plc_total: u64 = 0;
    let mut last_decoded_total: u64 = 0;
    let mut last_latency_ms: Option<u32> = None;
    let mut adaptive_fec = AdaptiveFec::new();

    // ── Playback-ring pacing ────────────────────────────────────────────
    // Frames are decoded into each peer's ring when the ring drops below a
    // low-water mark, not on a free-running 20ms clock. The old clock-paced
    // drain kept at most one frame in the ring while the device callback
    // pulls its whole period at once (26ms on a stock PipeWire desktop), so
    // whether a callback found the ring short was down to phase luck — and
    // silence gating re-rolls that phase at every talkspurt. Pacing on ring
    // level also absorbs device-vs-wall-clock drift in the jitter buffer,
    // where it's handled gracefully, instead of in the ring, where it isn't.
    // The low-water mark is the device's observed per-callback pull plus one
    // loop tick of margin; until a pull has been observed assume 20ms.
    let mut main_pull_frames: usize = 0;
    let mut stream_pull_frames: usize = 0;
    let mut last_pull_sample = Instant::now();
    let pull_sample_interval = Duration::from_secs(2);

    // ── Dedicated voice UDP recv thread ─────────────────────────────────────
    // Reads voice packets (AUDIO, STREAM_AUDIO, PING) from the voice socket
    // and forwards them to the audio processing thread. Video packets arrive
    // on a separate media socket handled by the video recv thread in mod.rs.
    //
    // The thread is joined on `'main loop` exit (Shutdown) below — we
    // set voice_recv_stop and wake its blocked read (`StopOnDrop`), drop
    // our channel-receiver end so its next try_send sees Disconnected, and
    // then join.
    // Datagrams reach this thread through an SPSC byte ring, each as a
    // record [len u16 LE][datagram] pushed in one piece: no allocation per
    // packet (the channel of Vecs it replaced allocated one each).
    let (audio_pkt_tx, mut audio_pkt_rx) = HeapRb::<u8>::new(VOICE_RX_RING_BYTES).split();
    let recv_drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let voice_recv_stop = Arc::new(AtomicBool::new(false));
    let voice_recv_waker = match Waker::new() {
        Ok(w) => Arc::new(w),
        Err(e) => {
            log::error!("[voice-recv] waker: {}", e);
            let _ = event_tx.send(VoiceEvent::Error(format!(
                "Voice receive couldn't start ({}) — reconnect to hear others",
                e
            )));
            return;
        }
    };
    let recv_socket = Arc::clone(&socket);
    let recv_event_tx = event_tx.clone();
    let recv_drops_clone = Arc::clone(&recv_drops);
    let voice_recv_stop_thread = Arc::clone(&voice_recv_stop);
    let voice_recv_waker_thread = Arc::clone(&voice_recv_waker);
    let voice_recv_handle = std::thread::Builder::new()
        .name("decibell-voice-recv".to_string())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            super::macos_qos::set_thread_qos_user_interactive();
            // Guarded like the audio and video threads: a panic here would
            // end incoming voice with nothing on screen.
            let panic_tx = recv_event_tx.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                voice_recv_thread(
                    recv_socket,
                    audio_pkt_tx,
                    recv_event_tx,
                    recv_drops_clone,
                    voice_recv_stop_thread,
                    voice_recv_waker_thread,
                );
            }));
            if let Err(e) = outcome {
                let msg = e
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| e.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown error".to_string());
                log::error!("[voice-recv] thread panicked: {}", msg);
                let _ = panic_tx.send(VoiceEvent::Error(format!(
                    "Voice receive crashed ({}) — reconnect to hear others",
                    msg
                )));
            }
        })
        .expect("spawn voice recv thread");
    // Stops the recv thread however this function ends. The normal exit
    // below sets the flag, wakes it and joins; a panic unwinding the
    // pipeline would otherwise leave the thread waiting on the socket forever.
    let stop_recv = StopOnDrop(Arc::clone(&voice_recv_stop), Arc::clone(&voice_recv_waker), Arc::clone(&socket));

    // One datagram at a time, copied out of the byte ring.
    let mut rx_dgram = [0u8; RECV_BUF_SIZE];

    // The reference's view of this pipeline's state, and what it plans from.
    macro_rules! aec_cx {
        () => {
            AecCx {
                chain: &mut chain,
                main_pull: &main_pull,
                render_ref_cons: &render_ref_cons,
                render_rate: &mut aec_render_rate,
                output_rate: output_sample_rate,
            }
        };
    }
    macro_rules! aec_want {
        () => {
            AecWant {
                voice: output_device_name.clone(),
                separate: separate_stream_enabled,
                stream: stream_output_device_name.clone(),
            }
        };
    }

    // ── Main loop ─────────────────────────────────────────────────────────────
    'main: loop {
        let loop_start = Instant::now();

        // 1. Drain control messages ────────────────────────────────────────────
        // A default-device change expands into the same hot-swaps a Settings
        // pick would send, queued here and handled first.
        let mut follow_default: std::collections::VecDeque<ControlMessage> = std::collections::VecDeque::new();
        loop {
            let next = match follow_default.pop_front() {
                Some(msg) => Ok(msg),
                None => control_rx.try_recv(),
            };
            match next {
                Ok(ControlMessage::DefaultInputChanged(role)) => {
                    use super::default_device_watch::followed_default_role;
                    if followed_default_role(input_device_name.as_deref()) == Some(role) {
                        log::info!("[pipeline] System default input ({:?}) changed — following it", role);
                        follow_default.push_back(ControlMessage::SetInputDevice(input_device_name.clone()));
                    } else if secondary_input.is_enabled()
                        && followed_default_role(secondary_input.device_name()) == Some(role)
                    {
                        log::info!("[pipeline] System default input ({:?}) changed — following it for secondary input", role);
                        secondary_input.reopen(&host, input_device_name.as_deref(), None);
                    }
                }
                Ok(ControlMessage::DefaultOutputChanged(role)) => {
                    use super::default_device_watch::{followed_default_role, DefaultRole};
                    if followed_default_role(output_device_name.as_deref()) == Some(role) {
                        log::info!("[pipeline] System default output ({:?}) changed — following it", role);
                        follow_default.push_back(ControlMessage::SetOutputDevice(output_device_name.clone()));
                    } else if chain.aec_enabled() && !studio_mode && role == DefaultRole::Console {
                        // Voice stays on its device; the echo canceller's
                        // second stage follows the OS console default (audit 2, C-6).
                        aec.default_output_changed(&mut aec_cx!());
                    }
                    if separate_stream_enabled
                        && followed_default_role(stream_output_device_name.as_deref()) == Some(role)
                    {
                        log::info!("[pipeline] System default output ({:?}) changed — following it for stream output", role);
                        follow_default.push_back(ControlMessage::SetStreamOutputDevice(stream_output_device_name.clone()));
                    }
                }
                Ok(ControlMessage::Shutdown) => break 'main,
                Ok(ControlMessage::SetMic { muted: m, deafened: d }) => {
                    // The core's record decides (deafening mutes, undeafening
                    // brings back the chosen mute): one record, so what the
                    // client shows is what is sent, whatever order the
                    // changes came in (`mic_state`).
                    muted = m;
                    deafened = d;
                }
                Ok(ControlMessage::SetVoiceThreshold(db)) => {
                    voice_threshold_db = db;
                }
                Ok(ControlMessage::SetVoiceBitrate(bps)) => {
                    log::info!("[pipeline] Live voice bitrate change: {} bps", bps);
                    current_voice_bitrate_bps = bps;
                    encoder.set_bitrate(bps);
                    if let Some(ref mut se) = stereo_encoder {
                        se.set_bitrate(bps);
                    }
                }
                Ok(ControlMessage::SetStreamVolume(v)) => {
                    stream_volume = v.max(0.0);
                }
                Ok(ControlMessage::SetStreamStereo(enabled)) => {
                    // The ring changes layout once what it holds has faded
                    // out and played (`StreamOut::layout_step`; audit 2, C-44).
                    stream_out.set_stereo_wanted(enabled);
                }
                Ok(ControlMessage::SetUserVolume(username, gain)) => {
                    log::info!("[pipeline] SetUserVolume: '{}' → gain={:.3}", username, gain);
                    user_volumes.insert(username, gain);
                }
                Ok(ControlMessage::SetInputDevice(name)) => {
                    let name = super::audio_device::normalize_device_name(name);
                    log::info!("[pipeline] Hot-swapping input device to: {:?}", name);
                    // Mid-word: the talkspurt ends on the wire before the old
                    // device closes. The flagged frame makes the listener fade
                    // out the last voice frame it holds; the new device's
                    // first frame then opens a new talkspurt (faded in).
                    let sending = if studio_mode { stereo_tx_gate.cut() } else { tx_gate.cut() };
                    if sending {
                        let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                        let stereo = stereo_encoder.as_ref().filter(|_| studio_mode);
                        if let Some(len) = talkspurt_end_frame(&encoder, stereo, muted, deafened, &mut flagged) {
                            if let Some(packet) = make_audio_packet(sequence, &flagged[..len]) {
                                let _ = socket.send(&packet.to_bytes());
                            }
                            super::clip::recorder().mark_own_voice_break();
                            sequence = sequence.wrapping_add(1);
                            last_voice_send = loop_start;
                        }
                    }
                    input_device_name = name.clone();
                    input_stream_opt = None; // drop old stream
                    capture_pull_frames.store(0, Ordering::Relaxed);
                    { let mut g = capture_cons.lock().unwrap(); while g.try_pop().is_some() {} }
                    chain.clear_capture();
                    stereo_chain.clear_capture();
                    match build_input_stream_with_mode(
                        &host,
                        name.as_deref(),
                        Arc::clone(&capture_prod),
                        None,
                        Some(Arc::clone(&capture_pull_frames)),
                        studio_mode,
                    ) {
                        Some((stream, rate)) => {
                            input_stream_opt = Some(stream);
                            input_sample_rate = rate;
                            chain.set_input_rate(rate);
                            stereo_chain.set_input_rate(rate);
                        }
                        None => {
                            input_stream_opt = None;
                            log::info!("[pipeline] Warning: no input device after hot-swap");
                        }
                    }
                    // Reset voice processor state on device change
                    if chain.reset_processor() {
                        if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                    }
                    // Re-evaluate duplicate-device guard on secondary input.
                    if secondary_input.is_enabled() {
                        secondary_input.reopen(&host, input_device_name.as_deref(), None);
                    }
                }
                Ok(ControlMessage::SetSecondaryInput(enabled, device)) => {
                    let device = super::audio_device::normalize_device_name(device);
                    log::info!("[pipeline] Secondary input: enabled={}, device={:?}", enabled, device);
                    secondary_input.configure(
                        &host,
                        enabled,
                        device,
                        input_device_name.as_deref(),
                        studio_mode,
                        None,
                    );
                }
                Ok(ControlMessage::SetSecondaryInputDevice(device)) => {
                    let device = super::audio_device::normalize_device_name(device);
                    log::info!("[pipeline] Secondary input device: {:?}", device);
                    secondary_input.configure(
                        &host,
                        secondary_input.is_enabled(),
                        device,
                        input_device_name.as_deref(),
                        studio_mode,
                        None,
                    );
                }
                Ok(ControlMessage::SetSecondaryInputVolume(gain)) => {
                    secondary_input.set_volume(gain);
                }
                Ok(ControlMessage::SetSecondaryInputProcessing(enabled)) => {
                    log::info!("[pipeline] Secondary input processing={}", enabled);
                    secondary_input.set_processing(enabled);
                }
                Ok(ControlMessage::SetOutputDevice(name)) => {
                    let name = super::audio_device::normalize_device_name(name);
                    log::info!("[pipeline] Hot-swapping output device to: {:?}", name);
                    output_device_name = name.clone();
                    // The old stream fades out before the rings it reads are
                    // emptied, and is closed once that has been played.
                    let old = output_stream.take();
                    let old_cues = old.as_ref().and_then(|o| o.cues.clone());
                    let old_sb = old.as_ref().and_then(|o| o.soundboard.clone());
                    if let Some(old) = old {
                        retire_output(old, &mut retiring);
                    }
                    // Stream audio on its own device plays on untouched.
                    if !separate_stream_enabled {
                        { let mut g = stream_cons.lock().unwrap(); while g.try_pop().is_some() {} }
                        stream_out.clear_accum();
                    }
                    for peer in remote_peers.values_mut() { peer.drain_ring(); }
                    let stream_here = (!separate_stream_enabled).then(|| (Arc::clone(&stream_cons), Arc::clone(&stream_stereo)));
                    match build_output_stream(&host, name.as_deref(), Arc::clone(&peers), stream_here, Arc::clone(&main_pull), &event_tx) {
                        Some(out) => {
                            output_sample_rate = out.rate;
                            output_stream = Some(out);
                        }
                        None => log::info!("[pipeline] Warning: no output device after hot-swap"),
                    }
                    main_output_changed(old_cues, old_sb, &output_stream);
                    #[cfg(target_os = "macos")]
                    {
                        _audio_workgroup = None;
                        _audio_workgroup = output_stream.as_ref().and_then(|out| {
                            super::macos_qos::AudioWorkgroupGuard::join_device(out.audio_device_id)
                        });
                    }
                    output_device_changed(&mut main_pull_frames, &main_pull);
                    aec_render_rate = output_sample_rate;
                    chain.set_render_rate(aec_render_rate);
                    if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                    if chain.aec_enabled() && !studio_mode {
                        aec.request(aec_want!(), Restart::All, &mut aec_cx!());
                    }
                    // Update every peer's resampler for the new output rate.
                    for peer in remote_peers.values_mut() {
                        peer.set_output_rate(output_sample_rate);
                    }
                    // Stream resampler: only update if stream plays on the same device
                    if !separate_stream_enabled {
                        stream_output_sample_rate = output_sample_rate;
                        stream_out.set_rate(output_sample_rate);
                    }
                    if mic_loopback.is_some() {
                        mic_loopback = super::mic_test::LoopbackOut::open(output_device_name.as_deref(), output_volume);
                    }
                }
                Ok(ControlMessage::SetSeparateStreamOutput(enabled, device)) => {
                    let device = super::audio_device::normalize_device_name(device);
                    log::info!("[pipeline] Separate stream output: enabled={}, device={:?}", enabled, device);
                    separate_stream_enabled = enabled;
                    stream_output_device_name = device.clone();
                    // Rebuild main output and stream output
                    let old = output_stream.take();
                    let old_cues = old.as_ref().and_then(|o| o.cues.clone());
                    let old_sb = old.as_ref().and_then(|o| o.soundboard.clone());
                    // Both fade together, then each is waited for.
                    if let Some(s) = &stream_output {
                        s.ctl.fade_out();
                    }
                    if let Some(old) = old {
                        retire_output(old, &mut retiring);
                    }
                    if let Some(old) = stream_output.take() {
                        retire_output(old, &mut retiring);
                    }
                    // Drain ring buffers to prevent stale audio causing delay
                    { let mut g = stream_cons.lock().unwrap(); while g.try_pop().is_some() {} }
                    for peer in remote_peers.values_mut() { peer.drain_ring(); }
                    stream_out.clear_accum();
                    if enabled {
                        // Main output: voice-only, on the device the user chose
                        if let Some(out) = build_output_stream(&host, output_device_name.as_deref(), Arc::clone(&peers), None, Arc::clone(&main_pull), &event_tx) {
                            output_sample_rate = out.rate;
                            output_stream = Some(out);
                        }
                        // Stream output: stream-only on separate device (may have different rate)
                        if let Some(out) = build_stream_output_stream(&host, device.as_deref(), Arc::clone(&stream_cons), Arc::clone(&stream_stereo), Arc::clone(&stream_pull), &event_tx) {
                            stream_output_sample_rate = out.rate;
                            stream_output = Some(out);
                        }
                    } else {
                        // Back to mixed mode — stream plays on same device as voice
                        if let Some(out) = build_output_stream(&host, output_device_name.as_deref(), Arc::clone(&peers), Some((Arc::clone(&stream_cons), Arc::clone(&stream_stereo))), Arc::clone(&main_pull), &event_tx) {
                            output_sample_rate = out.rate;
                            stream_output_sample_rate = out.rate;
                            output_stream = Some(out);
                        }
                    }
                    main_output_changed(old_cues, old_sb, &output_stream);
                    #[cfg(target_os = "macos")]
                    {
                        _audio_workgroup = None;
                        _audio_workgroup = output_stream.as_ref().and_then(|out| {
                            super::macos_qos::AudioWorkgroupGuard::join_device(out.audio_device_id)
                        });
                    }
                    output_device_changed(&mut main_pull_frames, &main_pull);
                    output_device_changed(&mut stream_pull_frames, &stream_pull);
                    aec_render_rate = output_sample_rate;
                    chain.set_render_rate(aec_render_rate);
                    if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                    if chain.aec_enabled() && !studio_mode {
                        aec.request(aec_want!(), Restart::All, &mut aec_cx!());
                    }
                    // Update every peer's resampler for the new voice output rate.
                    for peer in remote_peers.values_mut() {
                        peer.set_output_rate(output_sample_rate);
                    }
                    stream_out.set_rate(stream_output_sample_rate);
                }
                Ok(ControlMessage::SetStreamOutputDevice(name)) => {
                    if separate_stream_enabled {
                        let name = super::audio_device::normalize_device_name(name);
                        log::info!("[pipeline] Hot-swapping stream output device to: {:?}", name);
                        stream_output_device_name = name.clone();
                        if let Some(old) = stream_output.take() {
                            retire_output(old, &mut retiring);
                        }
                        // Drain stream ring buffer
                        { let mut g = stream_cons.lock().unwrap(); while g.try_pop().is_some() {} }
                        stream_out.clear_accum();
                        if let Some(out) = build_stream_output_stream(&host, name.as_deref(), Arc::clone(&stream_cons), Arc::clone(&stream_stereo), Arc::clone(&stream_pull), &event_tx) {
                            stream_output_sample_rate = out.rate;
                            // Rebuild stream resampler for the new device rate
                            stream_out.set_rate(out.rate);
                            stream_output = Some(out);
                            output_device_changed(&mut stream_pull_frames, &stream_pull);
                        }
                        if chain.aec_enabled() && !studio_mode {
                            aec.request(aec_want!(), Restart::Secondary, &mut aec_cx!());
                        }
                    }
                }
                Ok(ControlMessage::SetAecEnabled(enabled)) => {
                    log::info!("[pipeline] AEC enabled={}", enabled);
                    if chain.set_aec(enabled) {
                        if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                        if enabled && !studio_mode {
                            main_pull.set_aec_active(true);
                            aec.request(aec_want!(), Restart::All, &mut aec_cx!());
                        } else {
                            aec.cancel();
                            main_pull.set_aec_active(false);
                        }
                    }
                }
                Ok(ControlMessage::SetNoiseSuppressionLevel(level)) => {
                    log::info!("[pipeline] NS level={}", level);
                    if chain.set_ns_level(level) {
                        if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                    }
                    secondary_input.set_primary_ns_level(level);
                }
                Ok(ControlMessage::SetAgcEnabled(enabled)) => {
                    log::info!("[pipeline] AGC enabled={}", enabled);
                    if chain.set_agc(enabled) {
                        if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                    }
                    secondary_input.set_primary_agc(enabled);
                }
                Ok(ControlMessage::SetAutoSensitivity(enabled)) => {
                    log::info!("[pipeline] Auto sensitivity={}", enabled);
                    auto_sensitivity = enabled;
                }
                Ok(ControlMessage::SetStudioMode(enabled)) => {
                    // The stereo encoder first (audit 2, C-23): one that can't
                    // be made leaves the session as it is (mono, its capture
                    // untouched) instead of a stereo capture read as mono.
                    let new_encoder = if enabled && !studio_mode {
                        match StereoOpusEncoder::new_studio(current_voice_bitrate_bps) {
                            Ok(mut se) => {
                                se.set_packet_loss_perc(current_fec_perc);
                                Some(se)
                            }
                            Err(e) => {
                                log::error!("[pipeline] Failed to init studio stereo Opus encoder: {}", e);
                                let _ = event_tx.send(VoiceEvent::StudioMode(false));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    // Mid-word: the talkspurt ends on the wire, in the format
                    // the listeners are decoding, before the capture is
                    // reopened in the other one (audit 2, C-21: it was left
                    // open, as an input-device change no longer does).
                    let switched = studio_switch(
                        enabled,
                        new_encoder,
                        StudioSend {
                            studio_mode: &mut studio_mode,
                            tx_gate: &mut tx_gate,
                            stereo_tx_gate: &mut stereo_tx_gate,
                            encoder: &encoder,
                            stereo_encoder: &mut stereo_encoder,
                            muted,
                            deafened,
                            capture_cons: &capture_cons,
                            chain: &mut chain,
                            stereo_chain: &mut stereo_chain,
                        },
                        &mut |flagged| {
                            if let Some(packet) = make_audio_packet(sequence, flagged) {
                                let _ = socket.send(&packet.to_bytes());
                            }
                            super::clip::recorder().mark_own_voice_break();
                            sequence = sequence.wrapping_add(1);
                            last_voice_send = loop_start;
                        },
                        // The old capture stream goes before the ring it fed is emptied.
                        &mut || {
                            drop(input_stream_opt.take());
                            capture_pull_frames.store(0, Ordering::Relaxed);
                        },
                    );
                    if switched {
                        log::info!("[pipeline] Music / Studio Mode={}", enabled);
                        match build_input_stream_with_mode(
                            &host,
                            input_device_name.as_deref(),
                            Arc::clone(&capture_prod),
                            None,
                            Some(Arc::clone(&capture_pull_frames)),
                            studio_mode,
                        ) {
                            Some((stream, rate)) => {
                                input_stream_opt = Some(stream);
                                input_sample_rate = rate;
                                chain.set_input_rate(rate);
                                stereo_chain.set_input_rate(rate);
                            }
                            None => {
                                input_stream_opt = None;
                                log::info!("[pipeline] Warning: no input device after Studio Mode toggle");
                            }
                        }
                        if studio_mode {
                            // Studio Mode bypasses AEC completely: tear down loopbacks to save CPU.
                            aec.cancel();
                            chain.set_secondary_aec(false);
                            main_pull.set_aec_active(false);
                        } else if chain.aec_enabled() {
                            if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                            chain.set_secondary_aec(false);
                            main_pull.set_aec_active(true);
                            aec.request(aec_want!(), Restart::All, &mut aec_cx!());
                        }
                        let _ = event_tx.send(VoiceEvent::StudioMode(studio_mode));
                        // Rebuild secondary input stream in the matching mono/stereo layout.
                        let sec_dev = secondary_input.device_name().map(str::to_string);
                        secondary_input.configure(
                            &host,
                            secondary_input.is_enabled(),
                            sec_dev,
                            input_device_name.as_deref(),
                            studio_mode,
                            None,
                        );
                    }
                }
                Ok(ControlMessage::SetInputVolume(gain)) => {
                    chain.set_input_gain(gain);
                    stereo_chain.set_input_gain(gain);
                }
                Ok(ControlMessage::SetSpatialAudioEnabled(enabled)) => {
                    if enabled != spatial_audio_enabled {
                        log::info!("[pipeline] Spatial audio enabled={}", enabled);
                        // Each peer's ring changes layout in its next drain,
                        // once what it holds has faded out (audit 2, C-28).
                        spatial_audio_enabled = enabled;
                    }
                }
                Ok(ControlMessage::SetSpatialIgnoreStudioMode(ignore)) => {
                    if ignore != spatial_ignore_studio {
                        log::info!("[pipeline] Spatial ignore Studio Mode={}", ignore);
                        // Each Studio peer's ring changes layout in its next drain,
                        // once what it holds has faded out (a6).
                        spatial_ignore_studio = ignore;
                    }
                }
                Ok(ControlMessage::SetUserSpatialPosition(username, x, y)) => {
                    let pos = super::spatial::clamp_position(x, y);
                    spatial_positions.insert(username, pos);
                }
                Ok(ControlMessage::SetOutputVolume(gain)) => {
                    output_volume = gain.clamp(0.0, 2.0);
                    if let Some(ref mut lb) = mic_loopback {
                        lb.set_gain(output_volume);
                    }
                }
                Ok(ControlMessage::SetStreamDucking(enabled, amount)) => {
                    log::info!("[pipeline] Stream ducking enabled={} amount={}%", enabled, amount);
                    stream_ducker.set(enabled, amount);
                }
                Ok(ControlMessage::SetMicLoopback(enabled)) => {
                    log::info!("[pipeline] Mic loopback enabled={}", enabled);
                    mic_loopback = if enabled {
                        super::mic_test::LoopbackOut::open(output_device_name.as_deref(), output_volume)
                    } else {
                        None
                    };
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break 'main,
            }
        }

        // Deafened: the output callback ramps the voices down (and back up)
        // instead of the rings just running out mid-wave.
        if let Some(out) = &output_stream {
            out.ctl.set_voice(!deafened);
        }

        // 1a. Close output streams that were switched away from, once their
        // fade-out has been played.
        reap_retired(&mut retiring);

        // 1b. Feed AEC render reference ────────────────────────────────────────
        // Prefer the system-wide speaker loopback (cancels games, browser,
        // music, and Decibell); fall back cleanly to OutputMix's in-app tap
        // while loopback starts up, stops streaming or is unavailable, and
        // follow the OS default output (aec_reference.rs).
        //
        // - When capture DSP is paused (mic muted and gate closed), drain rings
        //   without feeding AEC3 so `RenderOverrun` never wipes converged state.
        // - When "Hear myself" (`mic_loopback`) is active, bypass primary system
        //   loopback (which carries our own voice) and use the in-app tap instead.
        if chain.aec_enabled() && !studio_mode {
            let testing = mic_loopback.is_some();
            let gate_muted = muted && !testing;
            let aec_mode = if !tx_gate.wants_processing(gate_muted) {
                super::aec_reference::AecFeedMode::DrainOnly
            } else if testing {
                super::aec_reference::AecFeedMode::InAppOnly
            } else {
                super::aec_reference::AecFeedMode::Normal
            };
            aec.tick_with_mode(loop_start, aec_mode, &mut aec_cx!());
        }

        // 2. Capture & encode → send UDP ──────────────────────────────────────
        //
        // The capture ring buffer carries i16 at the input device's native rate.
        // We drain available samples, resample to 48kHz if needed, and accumulate
        // in capture_48k_buf. When we have a full 960-sample frame, encode + send.
        if studio_mode {
            {
                let mut cons = capture_cons.lock().unwrap();
                stereo_chain.pull(&mut cons);
            }
            if let Some(mut frame) = stereo_chain.next_frame() {
                let testing = mic_loopback.is_some();
                let gate_muted = muted && !testing;
                let gain = stereo_chain.input_gain();
                let mic_clipping = if !gate_muted {
                    clip_detector.step_slice(&frame, gain)
                } else {
                    clip_detector.reset();
                    false
                };
                if muted && !deafened && !testing {
                    if let Some(state) = muted_speech.step_stereo(&frame, gain) {
                        let _ = event_tx.send(VoiceEvent::MutedSpeaking(state));
                    }
                } else if let Some(state) = muted_speech.reset() {
                    let _ = event_tx.send(VoiceEvent::MutedSpeaking(state));
                }

                // Studio Mode: raw full-range stereo (gain + safety limiter only;
                // bypasses HPF, AEC, NS, AGC, and neural auto sensitivity).
                stereo_chain.process_raw(&mut frame);
                let rms_db = capture_chain::rms_db(&frame);
                let (hotkey_gate, whisper_route) = crate::media::voice_gate::resolve(ring.is_some());
                let tx = stereo_tx_gate.step(
                    &mut frame,
                    rms_db,
                    voice_threshold_db,
                    gate_muted,
                    hotkey_gate,
                );
                let primary_transmit = tx.transmit_voice;
                let primary_tail = tx.tail_index;
                let primary_carries = primary_transmit || primary_tail.is_some();

                let sec = secondary_input.step_stereo_for_mix(gate_muted, hotkey_gate);
                let (sec_active, sec_tail, sec_carries) = match &sec {
                    Some((sec_frame, sec_tx)) => {
                        mix_frames_i16(&mut frame, primary_carries, sec_frame, sec_tx.carries_audio());
                        (sec_tx.is_active(), sec_tx.tail_index(), sec_tx.carries_audio())
                    }
                    None => (false, None, false),
                };

                let transmit_voice = primary_transmit || sec_active;
                let tail_index = if transmit_voice { None } else { primary_tail.or(sec_tail) };
                let pre_roll_frame = if sec_carries { None } else { tx.pre_roll };
                let meter_db = if sec_carries { capture_chain::rms_db(&frame) } else { rms_db };

                input_level_counter += 1;
                if input_level_counter >= 3 {
                    input_level_counter = 0;
                    if crate::events::input_level_reporting_enabled() {
                        let _ = event_tx.send(VoiceEvent::InputLevel(meter_db, mic_clipping));
                    }
                }

                if let Some(ref mut lb) = mic_loopback {
                    if transmit_voice || tail_index.is_some() {
                        let mut mono = [0i16; FRAME_SIZE];
                        for (i, m) in mono.iter_mut().enumerate() {
                            *m = ((frame[i * 2] as i32 + frame[i * 2 + 1] as i32) / 2) as i16;
                        }
                        lb.push_frame(&mono);
                    }
                }

                let net_transmit = !testing && !muted && transmit_voice;
                let speaking_change = if muted || testing || hotkey_gate == VoiceGate::Closed {
                    local_speaking.clear_immediate()
                } else {
                    local_speaking.process_transmitted(net_transmit, meter_db)
                };
                if let Some(state) = speaking_change {
                    let _ = event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                }
                let now_whispering = local_speaking.is_speaking() && whisper_route == WhisperRoute::Whisper;
                if now_whispering != local_whispering {
                    local_whispering = now_whispering;
                    let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), now_whispering));
                }
                let net_tail = (!testing && !muted).then_some(tail_index).flatten();
                let net_pre_roll = (!testing && !muted).then_some(pre_roll_frame).flatten();
                let send_as_whisper = whisper_route == WhisperRoute::Whisper && (net_transmit || net_tail.is_some());

                let should_send = if net_transmit || net_tail.is_some() {
                    last_voice_send = loop_start;
                    true
                } else if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                    last_voice_send = loop_start;
                    true
                } else {
                    false
                };

                if should_send {
                    if let Some(ref se) = stereo_encoder {
                        let flags = FLAG_STEREO
                            | if muted || testing { FLAG_MUTED } else { 0 }
                            | if deafened || testing { FLAG_DEAFENED } else { 0 }
                            | if net_transmit { 0 } else { FLAG_SILENCE }
                            | no_clip_flag();
                        let frames_to_send: [Option<(&[i16; STEREO_FRAME_SAMPLES], bool)>; 2] = [
                            net_pre_roll.as_ref().map(|f| (f, true)),
                            Some((&frame, net_transmit || net_tail.is_some())),
                        ];
                        for (f, carries_audio) in frames_to_send.into_iter().flatten() {
                            let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                            let encode_result = if carries_audio {
                                se.encode(f, &mut opus_out)
                            } else {
                                se.encode_silence(&mut opus_out)
                            };
                            match encode_result {
                                Ok(len) => {
                                    if carries_audio && !send_as_whisper {
                                        super::clip::recorder().record_own_voice(sequence, &opus_out[..len], true);
                                    }
                                    let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                                    flagged[0] = flags;
                                    flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                                    if frame_oversize(1 + len, ring.is_some()) {
                                        oversize.note(1 + len, ring.is_some(), loop_start);
                                    } else {
                                        let pkt = if send_as_whisper {
                                            make_whisper_packet(sequence, &flagged[..1 + len])
                                        } else {
                                            make_audio_packet(sequence, &flagged[..1 + len])
                                        };
                                        if let Some(packet) = pkt {
                                            let _ = socket.send(&packet.to_bytes());
                                        }
                                    }
                                    sequence = sequence.wrapping_add(1);
                                }
                                Err(e) => {
                                    let _ = event_tx.send(VoiceEvent::Error(format!("Stereo encode error: {}", e)));
                                }
                            }
                        }
                    }
                }
            } else if input_stream_opt.is_none() {
                let testing = mic_loopback.is_some();
                let gate_muted = muted && !testing;
                let (hotkey_gate, whisper_route) = crate::media::voice_gate::resolve(ring.is_some());
                if let Some((frame, sec_tx)) = secondary_input.step_stereo_standalone(gate_muted, hotkey_gate) {
                    let transmit_voice = sec_tx.is_active();
                    let tail_index = sec_tx.tail_index();
                    let meter_db = capture_chain::rms_db(&frame);
                    input_level_counter += 1;
                    if input_level_counter >= 3 {
                        input_level_counter = 0;
                        if crate::events::input_level_reporting_enabled() {
                            let _ = event_tx.send(VoiceEvent::InputLevel(meter_db, false));
                        }
                    }
                    if let Some(ref mut lb) = mic_loopback {
                        if transmit_voice || tail_index.is_some() {
                            let mut mono = [0i16; FRAME_SIZE];
                            for (i, m) in mono.iter_mut().enumerate() {
                                *m = ((frame[i * 2] as i32 + frame[i * 2 + 1] as i32) / 2) as i16;
                            }
                            lb.push_frame(&mono);
                        }
                    }
                    let net_transmit = !testing && !muted && transmit_voice;
                    let speaking_change = if muted || testing || hotkey_gate == VoiceGate::Closed {
                        local_speaking.clear_immediate()
                    } else {
                        local_speaking.process_transmitted(net_transmit, meter_db)
                    };
                    if let Some(state) = speaking_change {
                        let _ = event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                    }
                    let now_whispering = local_speaking.is_speaking() && whisper_route == WhisperRoute::Whisper;
                    if now_whispering != local_whispering {
                        local_whispering = now_whispering;
                        let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), now_whispering));
                    }
                    let net_tail = (!testing && !muted).then_some(tail_index).flatten();
                    let send_as_whisper = whisper_route == WhisperRoute::Whisper && (net_transmit || net_tail.is_some());
                    let should_send = if net_transmit || net_tail.is_some() {
                        last_voice_send = loop_start;
                        true
                    } else if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                        last_voice_send = loop_start;
                        true
                    } else {
                        false
                    };
                    if should_send {
                        if let Some(ref se) = stereo_encoder {
                            let flags = FLAG_STEREO
                                | if muted || testing { FLAG_MUTED } else { 0 }
                                | if deafened || testing { FLAG_DEAFENED } else { 0 }
                                | if net_transmit { 0 } else { FLAG_SILENCE }
                                | no_clip_flag();
                            let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                            let carries_audio = net_transmit || net_tail.is_some();
                            let encode_result = if carries_audio {
                                se.encode(&frame, &mut opus_out)
                            } else {
                                se.encode_silence(&mut opus_out)
                            };
                            if let Ok(len) = encode_result {
                                if carries_audio && !send_as_whisper {
                                    super::clip::recorder().record_own_voice(sequence, &opus_out[..len], true);
                                }
                                let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                                flagged[0] = flags;
                                flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                                if frame_oversize(1 + len, ring.is_some()) {
                                    oversize.note(1 + len, ring.is_some(), loop_start);
                                } else {
                                    let pkt = if send_as_whisper {
                                        make_whisper_packet(sequence, &flagged[..1 + len])
                                    } else {
                                        make_audio_packet(sequence, &flagged[..1 + len])
                                    };
                                    if let Some(packet) = pkt {
                                        let _ = socket.send(&packet.to_bytes());
                                    }
                                }
                                sequence = sequence.wrapping_add(1);
                            }
                        }
                    }
                } else if !secondary_input.has_stream() {
                    if let Some(state) = local_speaking.clear_immediate() {
                        let _ = event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                    }
                    if local_whispering {
                        local_whispering = false;
                        let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), false));
                    }
                    if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                        last_voice_send = loop_start;
                        if let Some(ref se) = stereo_encoder {
                            let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                            if let Ok(len) = se.encode_silence(&mut opus_out) {
                                let flags = FLAG_STEREO | FLAG_MUTED | FLAG_SILENCE | no_clip_flag();
                                let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                                flagged[0] = flags;
                                flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                                if let Some(packet) = make_audio_packet(sequence, &flagged[..1 + len]) {
                                    let _ = socket.send(&packet.to_bytes());
                                }
                                sequence = sequence.wrapping_add(1);
                            }
                        }
                    }
                }
            }
        } else {
            // Drain all available samples from the capture ring buffer and
            // resample them to 48kHz (capture_chain.rs).
            {
                let mut cons = capture_cons.lock().unwrap();
                chain.pull(&mut cons);
            } // release capture_cons lock

            // A full Opus frame (960 samples at 48kHz = 20ms), when captured.
            if let Some(mut frame) = chain.next_frame() {
                let testing = mic_loopback.is_some();
                let gate_muted = muted && !testing;
                // Detect raw/pre-limiter mic clipping and speaking-while-muted
                // before DSP modifies the frame.
                let mic_clipping = if !gate_muted {
                    clip_detector.step(&frame, chain.input_gain())
                } else {
                    clip_detector.reset();
                    false
                };
                if muted && !deafened && !testing {
                    if let Some(state) = muted_speech.step(&frame, chain.input_gain()) {
                        let _ = event_tx.send(VoiceEvent::MutedSpeaking(state));
                    }
                } else if let Some(state) = muted_speech.reset() {
                    let _ = event_tx.send(VoiceEvent::MutedSpeaking(state));
                }

                // ── Voice processing (AEC / NS / AGC) ────────────────────────
                // Process BEFORE threshold check so AGC-boosted levels are what
                // the threshold sees. Previous order caused AGC to boost quiet
                // audio after the gate had already decided to fade it out,
                // producing robotic popping artifacts.
                if tx_gate.wants_processing(gate_muted) {
                    chain.process(&mut frame);
                }

                // RMS in dB on the PROCESSED frame (post-NS/AGC)
                let rms_db = capture_chain::rms_db(&frame);
                let vad_prob = chain.last_vad_prob();
                // Push-to-talk / push-to-mute / push-to-whisper (global hotkeys) force
                // the gate either way (capture_chain.rs `TxGate`, with the edge shaping).
                let (hotkey_gate, whisper_route) = crate::media::voice_gate::resolve(ring.is_some());
                let tx = tx_gate.step_with_vad(
                    &mut frame,
                    rms_db,
                    voice_threshold_db,
                    auto_sensitivity,
                    vad_prob,
                    gate_muted,
                    hotkey_gate,
                );
                let primary_transmit = tx.transmit_voice;
                let primary_tail = tx.tail_index;
                let primary_carries = primary_transmit || primary_tail.is_some();
                let gate_opened = tx.opened;

                let sec = secondary_input.step_mono_for_mix(gate_muted, hotkey_gate);
                let (sec_active, sec_tail, sec_carries) = match &sec {
                    Some((sec_frame, sec_tx)) => {
                        mix_frames_i16(&mut frame, primary_carries, sec_frame, sec_tx.carries_audio());
                        (sec_tx.is_active(), sec_tx.tail_index(), sec_tx.carries_audio())
                    }
                    None => (false, None, false),
                };

                let transmit_voice = primary_transmit || sec_active;
                let tail_index = if transmit_voice { None } else { primary_tail.or(sec_tail) };
                let pre_roll_frame = if sec_carries { None } else { tx.pre_roll };
                let meter_db = if sec_carries { capture_chain::rms_db(&frame) } else { rms_db };

                // Emit input level + clipping for the UI meter (~every 60ms) —
                // only while Settings → Audio's meter has reporting switched on
                // (set_input_level_reporting); nothing else listens.
                input_level_counter += 1;
                if input_level_counter >= 3 {
                    input_level_counter = 0;
                    if crate::events::input_level_reporting_enabled() {
                        let _ = event_tx.send(VoiceEvent::InputLevel(meter_db, mic_clipping));
                    }
                }

                if let Some(ref mut lb) = mic_loopback {
                    if transmit_voice || tail_index.is_some() {
                        lb.push_frame(&frame);
                    }
                }

                // Speaking detection for the UI speaking ring: mirrors actual audible transmission
                // across auto-sensitivity, manual threshold, push-to-talk, and secondary inputs.
                let net_transmit = !testing && !muted && transmit_voice;
                let speaking_change = if muted || testing || hotkey_gate == VoiceGate::Closed {
                    local_speaking.clear_immediate()
                } else {
                    local_speaking.process_transmitted(net_transmit, meter_db)
                };
                if let Some(state) = speaking_change {
                    let _ =
                        event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                }
                let now_whispering = local_speaking.is_speaking() && whisper_route == WhisperRoute::Whisper;
                if now_whispering != local_whispering {
                    local_whispering = now_whispering;
                    let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), now_whispering));
                }
                let net_tail = (!testing && !muted).then_some(tail_index).flatten();
                let net_pre_roll = (!testing && !muted).then_some(pre_roll_frame).flatten();
                let send_as_whisper = whisper_route == WhisperRoute::Whisper && (net_transmit || net_tail.is_some());

                // ── Silence-transmission gating ──────────────────────────
                // When actively transmitting voice, send every 20ms frame.
                // Otherwise (muted, VAD gate closed, or the speech tail ended)
                // fall back to one keepalive per KEEPALIVE_INTERVAL so we stop
                // spraying the relay with silent packets. `net_transmit`
                // already accounts for mute and mic loopback testing.
                let should_send = if net_transmit {
                    last_voice_send = loop_start;
                    true
                } else if net_tail.is_some() {
                    last_voice_send = loop_start;
                    true
                } else if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                    last_voice_send = loop_start;
                    true
                } else {
                    false
                };

                if should_send {
                    if let Some(d) = audio_dump.as_mut() {
                        if gate_opened && !testing { d.event(&format!("TX gate open rms={:.0}dB pre_roll={}", rms_db, net_pre_roll.is_some())); }
                        if net_tail == Some(0) { d.event(&format!("TX gate close (60ms fade) rms={:.0}dB", rms_db)); }
                    }
                    // Flags byte: muted | deafened | silence (tail / keepalive) | no_clip
                    let flags = if muted || testing { FLAG_MUTED } else { 0 }
                        | if deafened || testing { FLAG_DEAFENED } else { 0 }
                        | if net_transmit { 0 } else { FLAG_SILENCE }
                        | no_clip_flag();
                    // Pre-roll goes out first, then this frame; both as voice.
                    let frames_to_send: [Option<(&[i16; FRAME_SIZE], bool)>; 2] = [
                        net_pre_roll.as_ref().map(|f| (f, true)),
                        Some((&frame, net_transmit || net_tail.is_some())),
                    ];
                    for (f, carries_audio) in frames_to_send.into_iter().flatten() {
                        // Encode real audio for voice and tail frames; true
                        // silence for keepalives so nothing leaks. With DTX
                        // off (a9), each keepalive is one VBR-coded frame of
                        // digital silence, sent twice a second while gated:
                        // measured 45-46 bytes at 64 kbps (92 the first after
                        // speech) and 365-366 at 320 kbps (436 the first);
                        // bounded by the bitrate's per-frame budget
                        // (`voice_sim_tests::keepalives_stay_small_without_dtx`).
                        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                        let encode_result = if carries_audio {
                            encoder.encode(f, &mut opus_out)
                        } else {
                            encoder.encode_silence(&mut opus_out)
                        };
                        match encode_result {
                            Ok(len) => {
                                if carries_audio && !send_as_whisper {
                                    super::clip::recorder().record_own_voice(sequence, &opus_out[..len], false);
                                }
                                let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                                flagged[0] = flags;
                                flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                                if frame_oversize(1 + len, ring.is_some()) {
                                    // Plain path: unreachable with MAX_OPUS_FRAME_SIZE = cap - 1
                                    // (kept as the explicit no-truncation guard). Sealed path:
                                    // 1,172 to 1,199 bytes can't take the seal.
                                    oversize.note(1 + len, ring.is_some(), loop_start);
                                } else {
                                    let pkt = if send_as_whisper {
                                        make_whisper_packet(sequence, &flagged[..1 + len])
                                    } else {
                                        make_audio_packet(sequence, &flagged[..1 + len])
                                    };
                                    if let Some(packet) = pkt {
                                        let _ = socket.send(&packet.to_bytes());
                                    }
                                }
                                // (None: no epoch keys yet / quarantined — the frame is skipped.)
                                sequence = sequence.wrapping_add(1);
                            }
                            Err(e) => {
                                let _ = event_tx.send(VoiceEvent::Error(format!("Encode error: {}", e)));
                            }
                        }
                    }
                }
            } else if input_stream_opt.is_none() {
                let testing = mic_loopback.is_some();
                let gate_muted = muted && !testing;
                let (hotkey_gate, whisper_route) = crate::media::voice_gate::resolve(ring.is_some());
                if let Some((frame, sec_tx)) = secondary_input.step_mono_standalone(gate_muted, hotkey_gate) {
                    let transmit_voice = sec_tx.is_active();
                    let tail_index = sec_tx.tail_index();
                    let meter_db = capture_chain::rms_db(&frame);
                    input_level_counter += 1;
                    if input_level_counter >= 3 {
                        input_level_counter = 0;
                        if crate::events::input_level_reporting_enabled() {
                            let _ = event_tx.send(VoiceEvent::InputLevel(meter_db, false));
                        }
                    }
                    if let Some(ref mut lb) = mic_loopback {
                        if transmit_voice || tail_index.is_some() {
                            lb.push_frame(&frame);
                        }
                    }
                    let net_transmit = !testing && !muted && transmit_voice;
                    let speaking_change = if muted || testing || hotkey_gate == VoiceGate::Closed {
                        local_speaking.clear_immediate()
                    } else {
                        local_speaking.process_transmitted(net_transmit, meter_db)
                    };
                    if let Some(state) = speaking_change {
                        let _ = event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                    }
                    let now_whispering = local_speaking.is_speaking() && whisper_route == WhisperRoute::Whisper;
                    if now_whispering != local_whispering {
                        local_whispering = now_whispering;
                        let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), now_whispering));
                    }
                    let net_tail = (!testing && !muted).then_some(tail_index).flatten();
                    let send_as_whisper = whisper_route == WhisperRoute::Whisper && (net_transmit || net_tail.is_some());
                    let should_send = if net_transmit || net_tail.is_some() {
                        last_voice_send = loop_start;
                        true
                    } else if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                        last_voice_send = loop_start;
                        true
                    } else {
                        false
                    };
                    if should_send {
                        let flags = if muted || testing { FLAG_MUTED } else { 0 }
                            | if deafened || testing { FLAG_DEAFENED } else { 0 }
                            | if net_transmit { 0 } else { FLAG_SILENCE }
                            | no_clip_flag();
                        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                        let carries_audio = net_transmit || net_tail.is_some();
                        let encode_result = if carries_audio {
                            encoder.encode(&frame, &mut opus_out)
                        } else {
                            encoder.encode_silence(&mut opus_out)
                        };
                        if let Ok(len) = encode_result {
                            if carries_audio && !send_as_whisper {
                                super::clip::recorder().record_own_voice(sequence, &opus_out[..len], false);
                            }
                            let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                            flagged[0] = flags;
                            flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                            if frame_oversize(1 + len, ring.is_some()) {
                                oversize.note(1 + len, ring.is_some(), loop_start);
                            } else {
                                let pkt = if send_as_whisper {
                                    make_whisper_packet(sequence, &flagged[..1 + len])
                                } else {
                                    make_audio_packet(sequence, &flagged[..1 + len])
                                };
                                if let Some(packet) = pkt {
                                    let _ = socket.send(&packet.to_bytes());
                                }
                            }
                            sequence = sequence.wrapping_add(1);
                        }
                    }
                } else if !secondary_input.has_stream() {
                    if let Some(state) = local_speaking.clear_immediate() {
                        let _ = event_tx.send(VoiceEvent::SpeakingChanged("__local__".to_string(), state));
                    }
                    if local_whispering {
                        local_whispering = false;
                        let _ = event_tx.send(VoiceEvent::WhisperingChanged("__local__".to_string(), false));
                    }
                    // No mic — send a keepalive at KEEPALIVE_INTERVAL (NOT every
                    // ~5ms loop iteration) so the server keeps our endpoint mapping
                    // and we can still hear other participants.
                    if last_voice_send.elapsed() >= KEEPALIVE_INTERVAL {
                        last_voice_send = loop_start;
                        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
                        if let Ok(len) = encoder.encode_silence(&mut opus_out) {
                            let flags = FLAG_MUTED | FLAG_SILENCE | no_clip_flag(); // no mic = effectively muted
                            let mut flagged = [0u8; MAX_OPUS_FRAME_SIZE + 1];
                            flagged[0] = flags;
                            flagged[1..1 + len].copy_from_slice(&opus_out[..len]);
                            if let Some(packet) = make_audio_packet(sequence, &flagged[..1 + len]) {
                                let _ = socket.send(&packet.to_bytes());
                            }
                            sequence = sequence.wrapping_add(1);
                        }
                    }
                }
            }
        }

        // 3. Send ping every 3s ────────────────────────────────────────────────
        let ping_due = match last_ping_time {
            None => true,
            Some(t) => {
                let every = if last_latency_ms.is_some() { ping_interval } else { PING_INTERVAL_UNANSWERED };
                t.elapsed() >= every
            }
        };
        if ping_due {
            if last_latency_ms.is_some() && ping_awaiting_reply {
                ping_missed_since_stats = true;
            }
            let ts_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let ping_pkt = UdpAudioPacket::new_ping(&sender_id, ts_ns);
            let _ = socket.send(&ping_pkt.to_bytes());
            last_ping_time = Some(Instant::now());
            if last_latency_ms.is_some() {
                ping_awaiting_reply = true;
            }
        }

        // 4. Drain audio packets from recv thread ─────────────────────────────
        // The dedicated recv thread reads the UDP socket and hands every
        // datagram over through the byte ring. We only see audio/ping packets
        // here — video packets go to the video thread, never touching this loop.
        let mut pkt_count_this_iter = 0u32;
        let mut peers_changed = false;
        if !audio_pkt_rx.write_is_held() && audio_pkt_rx.is_empty() {
            // The recv thread is gone (it reported why) and left nothing.
            break 'main;
        }
        {
            let rx = VoiceRx {
                ring: ring.as_ref(),
                self_key: &self_key,
                output_rate: output_sample_rate,
                event_tx: &event_tx,
            };
            while let Some(n) = pop_datagram(&mut audio_pkt_rx, &mut rx_dgram) {
                pkt_count_this_iter += 1;
                match on_voice_datagram(&mut rx_dgram[..n], &rx, &mut remote_peers, &Instant::now) {
                    Datagram::Ping(rtt_ms) => {
                        last_latency_ms = Some(rtt_ms);
                        ping_awaiting_reply = false;
                    }
                    Datagram::NewPeer => peers_changed = true,
                    Datagram::Other => {}
                }
            }
        }
        if peers_changed {
            refresh_peer_list(&peers, &remote_peers);
        }

        // 4b. Drain jitter buffers → decode → push to per-peer ring ─────────
        let drain_now = Instant::now();
        // Clock-paced fallback only: cap how far behind drain times can fall
        // so a stall doesn't fire dozens of frames in one burst.
        let max_behind = Duration::from_millis(100);

        // Refresh the device pull estimate every couple of seconds.
        if drain_now.duration_since(last_pull_sample) >= pull_sample_interval {
            last_pull_sample = drain_now;
            let m = main_pull.take_recent_max();
            if m > 0 && m != main_pull_frames {
                log::info!("[pipeline] Output pull size: {} frames @ {}Hz", m, output_sample_rate);
                main_pull_frames = m;
            }
            // A callback gap of 3+ pulls means the device stalled under us
            // (xrun) — that's a pop no amount of ring priming prevents.
            let gap_us = main_pull.take_max_gap_us();
            if main_pull_frames > 0 && gap_us > 3 * (main_pull_frames as u64 * 1_000_000 / output_sample_rate as u64) {
                log::warn!("[pipeline] Output callback gap {:.1}ms (pull is {:.1}ms) — device xrun?",
                    gap_us as f64 / 1000.0, main_pull_frames as f64 * 1000.0 / output_sample_rate as f64);
                if let Some(d) = audio_dump.as_mut() { d.event(&format!("OUTPUT CALLBACK GAP {:.1}ms", gap_us as f64 / 1000.0)); }
            }
            if let Some(d) = audio_dump.as_mut() { d.flush(); }
            let m = stream_pull.take_recent_max();
            if m > 0 && m != stream_pull_frames {
                log::info!("[pipeline] Stream output pull size: {} frames @ {}Hz", m, stream_output_sample_rate);
                stream_pull_frames = m;
            }
            let cap_pull = capture_pull_frames.load(Ordering::Relaxed);
            let cap_ring = capture_cons.lock().map(|c| c.occupied_len()).unwrap_or(0);
            let aec_delay_ms = estimate_aec_delay_ms(
                main_pull_frames,
                output_sample_rate,
                cap_pull,
                input_sample_rate,
                cap_ring,
            );
            chain.set_aec_delay_ms(aec_delay_ms);
            if aec.secondary_active() {
                let (sec_pull, sec_rate) = if separate_stream_enabled {
                    (stream_pull_frames, stream_output_sample_rate)
                } else {
                    (0, aec.secondary_render_rate())
                };
                let sec_delay_ms = estimate_aec_delay_ms(
                    sec_pull,
                    sec_rate,
                    cap_pull,
                    input_sample_rate,
                    cap_ring,
                );
                chain.set_secondary_aec_delay_ms(sec_delay_ms);
            }
        }

        // Voice rings are paced by their consumer when there is one and we're
        // actually feeding them. With no output stream, or while deafened
        // (decode for the speaking indicator, never push), the ring would
        // never move — fall back to the 20ms clock.
        let voice_ring_paced = output_stream.is_some() && !deafened;
        let voice_low_water = low_water_samples(main_pull_frames, output_sample_rate, 1);
        let voice_prime = prime_frames(voice_low_water, output_sample_rate, 1);

        let stream_ring_paced = if separate_stream_enabled { stream_output.is_some() } else { output_stream.is_some() };

        // Drain voice for every peer first so speaking states are current before
        // stream ducking decides whether to attenuate stream audio this tick.
        for peer in remote_peers.values_mut() {
            if drain_now.duration_since(peer.voice_drain_time) > max_behind {
                peer.voice_drain_time = drain_now - max_behind;
            }
            // ── Voice jitter buffer ──
            drain_peer_voice(peer, &mut VoiceDrain {
                now: drain_now,
                ring_paced: voice_ring_paced,
                low_water: voice_low_water,
                prime: voice_prime,
                deafened,
                output_volume,
                user_volumes: &user_volumes,
                spatial_enabled: spatial_audio_enabled,
                spatial_ignore_studio,
                spatial_positions: Some(&spatial_positions),
                event_tx: &event_tx,
                dump: audio_dump.as_mut(),
            });
        }

        let any_remote_speaking = !deafened && remote_peers.values().any(|peer| {
            peer.speaking.is_speaking()
                && user_volumes.get(peer.name.as_str()).copied().unwrap_or(1.0) > 0.0
        });

        // ── Stream audio: every watched stream's, mixed into the stream ring ──
        stream_tick(
            &mut remote_peers,
            &mut stream_out,
            &StreamRing { prod: &stream_prod, cons: &stream_cons, stereo: &stream_stereo },
            &StreamTick {
                now: drain_now,
                ring_paced: stream_ring_paced,
                pull_frames: if separate_stream_enabled { stream_pull_frames } else { main_pull_frames },
                rate: stream_output_sample_rate,
                volume: stream_volume,
                any_remote_speaking,
            },
            &mut stream_ducker,
        );

        // 4b'. Debug dump: device output tap + ring-dry detection ─────────
        if let Some(d) = audio_dump.as_mut() {
            if let Some(c) = tap_cons.as_mut() {
                let mut buf: Vec<i16> = Vec::with_capacity(c.occupied_len());
                while let Some(s) = c.try_pop() { buf.push(s); }
                if !buf.is_empty() { d.output_samples(&buf, output_sample_rate); }
            }
            for peer in remote_peers.values() {
                if voice_ring_paced && peer.ring_len() == 0
                    && (peer.voice_jitter.is_ready() || peer.voice_jitter.is_expanding())
                {
                    d.event(&format!("{} RING DRY while audio expected (jb={})", peer.name, peer.voice_jitter.len()));
                }
            }
        }

        // 5. Clean up stale remote peers (no packet for > 5s) ─────────────────
        if remove_stale_peers(&mut remote_peers, Instant::now(), &event_tx) {
            refresh_peer_list(&peers, &remote_peers);
        }

        // 6a. Connection-stats sample for the user-panel telemetry popover.
        // Aggregated across all remote peers — for the typical 1-2 peer
        // voice channel this is a faithful "how's my connection" reading.
        // packet_loss_pct is computed from the delta of plc/decoded counters
        // so it tracks the actual recent window, not session totals.
        if last_stats_time.elapsed() >= stats_interval {
            let mut plc_total: u64 = 0;
            let mut decoded_total: u64 = 0;
            for (_, p) in remote_peers.iter() {
                plc_total = plc_total.saturating_add(p.voice_jitter.plc_frames);
                decoded_total = decoded_total.saturating_add(p.voice_jitter.decoded_frames);
            }
            let plc_delta = plc_total.saturating_sub(last_plc_total);
            let decoded_delta = decoded_total.saturating_sub(last_decoded_total);
            let total_delta = plc_delta + decoded_delta;
            let packet_loss_pct = if total_delta == 0 {
                0.0
            } else {
                (plc_delta as f32 / total_delta as f32) * 100.0
            };
            let _ = event_tx.send(VoiceEvent::ConnectionStats {
                latency_ms: last_latency_ms,
                packet_loss_pct,
            });
            let rx_loss = (total_delta > 0).then_some(packet_loss_pct);
            let ping_missed = std::mem::take(&mut ping_missed_since_stats);
            if let Some(new_perc) = adaptive_fec.update(rx_loss, ping_missed) {
                current_fec_perc = new_perc;
                encoder.set_packet_loss_perc(new_perc);
                if let Some(ref mut se) = stereo_encoder {
                    se.set_packet_loss_perc(new_perc);
                }
                log::info!(
                    "[pipeline] Adaptive Opus FEC: packet_loss_perc={}% (rx_loss={:.1}%, ping_missed={})",
                    new_perc,
                    packet_loss_pct,
                    ping_missed
                );
            }
            last_plc_total = plc_total;
            last_decoded_total = decoded_total;
            last_stats_time = Instant::now();
        }

        // 6. Periodic diagnostics (every 5s) ────────────────────────────────
        static DIAG_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let iter_num = DIAG_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if iter_num % 1000 == 999 { // ~every 5s (5ms per iter)
            // Read on the producer's side: the consumer's lock is the output
            // callback's, and taking it here could make a callback miss it.
            let stream_fill = stream_prod.lock().map(|p| p.occupied_len()).unwrap_or(0);
            let recv_drop_total = recv_drops.load(std::sync::atomic::Ordering::Relaxed);
            let peer_stats: Vec<String> = remote_peers.values().map(|p| { let n = &p.name;
                format!("{}(j={:.1}ms tgt={} buf={} ring={} plc={} exp={} under={} drop={})",
                    n, p.voice_jitter.jitter_ms(), p.voice_jitter.target(), p.voice_jitter.len(), p.ring_len(),
                    p.voice_jitter.plc_frames, p.voice_jitter.expand_frames, p.voice_jitter.underruns,
                    p.voice_jitter.dropped_frames)
            }).collect();
            log::info!("[pipeline] diag: peers=[{}], pull={}fr low_water={} short_pulls={} stream_buf={}/{}, recv_drops={}, pkts_this_iter={}",
                peer_stats.join(", "), main_pull_frames, voice_low_water, main_pull.short_pulls(), stream_fill, BUF_CAP, recv_drop_total, pkt_count_this_iter);
        }

        // 7. Sleep if loop finished under 5ms ──────────────────────────────────
        let elapsed = loop_start.elapsed();
        let target = Duration::from_millis(5);
        if elapsed < target {
            std::thread::sleep(target - elapsed);
        }
    }

    // The microphone closes first (the OS's indicator goes out at once).
    drop(input_stream_opt);
    // Voice and stream audio fade out (5 ms, in the callbacks) instead of
    // being cut when the streams close.
    if let Some(out) = &output_stream {
        out.ctl.set_program(false);
    }
    if let Some(out) = &stream_output {
        out.ctl.fade_out();
    }
    // Signal the voice recv thread to exit and join it before letting
    // the audio thread return. Without the stop flag and the wake the recv
    // loop would sit in its wait until the next packet (silent channels
    // never get one), and `.join()` upstream would block the whole
    // shutdown; the wake ends its wait at once.
    drop(stop_recv); // sets the flag and wakes the read
    drop(audio_pkt_rx);
    let _ = voice_recv_handle.join();
    if let Some(out) = &output_stream {
        // Interface sounds playing in this output's mix (the "disconnect"
        // sound of this very leave) finish on it: later ones play elsewhere,
        // the ring moves. The callback wakes this thread as each ends.
        if let Some(bus) = &out.soundboard {
            soundboard::retire_live(bus);
        }
        if let Some(bus) = &out.cues {
            cue::retire_live(bus);
            let deadline = Instant::now() + Duration::from_secs(3);
            while bus.busy() > 0 {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::park_timeout(deadline - now);
            }
        }
        // Then the stream itself: faded (already silent, normally) and the
        // device handed its buffer's worth of silence before it closes.
        out.ctl.fade_out_and_wait(DEVICE_BUFFER_MS, Duration::from_millis(150));
    }
    drop(retiring);
    drop(stream_output);
    drop(output_stream);
}

// ── Voice receive, per datagram and per peer ────────────────────────────────

/// A sender's 32-byte id as it is on the wire (NUL-padded): the key peers
/// are held under, so a packet needs no String to find its peer.
pub(crate) type PeerKey = [u8; SENDER_ID_SIZE];

/// `id` as it appears on the wire (NUL-padded, cut at 32 bytes).
pub(crate) fn peer_key(id: &str) -> PeerKey {
    let mut k = [0u8; SENDER_ID_SIZE];
    let b = id.as_bytes();
    let n = b.len().min(SENDER_ID_SIZE);
    k[..n].copy_from_slice(&b[..n]);
    k
}

/// The id's text up to its first NUL, when it is UTF-8 (the relay stamps a
/// decimal uid). `None` can't name a member of the key ring or a watch, as
/// its lossy text (what a String key held before) couldn't.
fn key_str(key: &PeerKey) -> Option<&str> {
    let end = key.iter().position(|&b| b == 0).unwrap_or(SENDER_ID_SIZE);
    std::str::from_utf8(&key[..end]).ok()
}

/// The id's text for a new peer (lossy, as `UdpAudioPacket::sender_id_str`).
fn key_name(key: &PeerKey) -> String {
    let end = key.iter().position(|&b| b == 0).unwrap_or(SENDER_ID_SIZE);
    String::from_utf8_lossy(&key[..end]).into_owned()
}

/// Bytes of the recv thread → audio thread datagram ring: ~1,000 voice
/// packets, a second of five talking peers, far past any stall the audio
/// thread has (a device hot-swap). The channel it replaced held 1,024.
pub(crate) const VOICE_RX_RING_BYTES: usize = 256 * 1024;

/// Push one datagram as a record. `rec` is the datagram with two spare bytes
/// in front of it (`rec[2..]`), which take its length. False when the ring has
/// no room (the packet is dropped; the jitter buffer conceals it).
pub(crate) fn push_datagram(prod: &mut ringbuf::HeapProd<u8>, rec: &mut [u8]) -> bool {
    let len = rec.len() - 2;
    if len > u16::MAX as usize || prod.vacant_len() < rec.len() {
        return false;
    }
    rec[..2].copy_from_slice(&(len as u16).to_le_bytes());
    prod.push_slice(rec) == rec.len()
}

/// Pop the next whole record into `out`; its length, or None when none is
/// there.
pub(crate) fn pop_datagram(cons: &mut ringbuf::HeapCons<u8>, out: &mut [u8]) -> Option<usize> {
    let mut hdr = [0u8; 2];
    if cons.peek_slice(&mut hdr) < 2 {
        return None;
    }
    let len = u16::from_le_bytes(hdr) as usize;
    if cons.occupied_len() < 2 + len {
        return None; // never: a record is pushed in one piece
    }
    cons.skip(2);
    if len > out.len() {
        cons.skip(len);
        return Some(0);
    }
    cons.pop_slice(&mut out[..len]);
    Some(len)
}

/// What `on_voice_datagram` needs from the pipeline.
pub(crate) struct VoiceRx<'a> {
    /// The channel's MLS key ring; None on the plain (P2P) path.
    pub ring: Option<&'a crate::media::frame_crypto::SharedKeyRing>,
    /// Our own id: our packets reflected back are ignored.
    pub self_key: &'a PeerKey,
    pub output_rate: u32,
    pub event_tx: &'a std::sync::mpsc::Sender<VoiceEvent>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Datagram {
    Other,
    /// Our PING came back: the round trip in ms (PingMeasured sent).
    Ping(u32),
    /// A peer heard for the first time: the output's peer list must be rebuilt.
    NewPeer,
}

/// Section 4 of the loop for one datagram: a PING echo, or a peer's audio
/// or stream audio opened (in place, when sealed) into its jitter buffer.
/// Strict: in an encrypted channel only sealed audio that opens under the
/// sender's epoch key is heard; on the plain (P2P) path only plain. Allocates
/// nothing for a known peer. `clock` is read where the loop read
/// `Instant::now()` before (once the packet is opened, and again as it goes
/// into the jitter buffer: its arrival for the jitter estimate), so the
/// buffer sees each packet at the same point as before.
pub(crate) fn on_voice_datagram(
    dgram: &mut [u8],
    rx: &VoiceRx<'_>,
    remote_peers: &mut HashMap<PeerKey, PeerAudio>,
    clock: &dyn Fn() -> Instant,
) -> Datagram {
    use crate::media::frame_crypto::{
        self, Kind, PACKET_TYPE_AUDIO_SEALED, PACKET_TYPE_STREAM_AUDIO_SEALED,
        PACKET_TYPE_WHISPER_AUDIO_SEALED,
    };
    // Header as `UdpAudioPacket::from_bytes` reads it, payload left in place.
    if dgram.len() < AUDIO_HEADER_SIZE {
        return Datagram::Other;
    }
    let packet_type = dgram[0];
    let mut key: PeerKey = [0u8; SENDER_ID_SIZE];
    key.copy_from_slice(&dgram[1..1 + SENDER_ID_SIZE]);
    let sequence = u16::from_le_bytes([dgram[33], dgram[34]]);
    let payload_size = u16::from_le_bytes([dgram[35], dgram[36]]) as usize;
    if payload_size > MAX_PAYLOAD_SIZE || dgram.len() < AUDIO_HEADER_SIZE + payload_size {
        return Datagram::Other;
    }
    let payload = &mut dgram[AUDIO_HEADER_SIZE..AUDIO_HEADER_SIZE + payload_size];

    if packet_type == PACKET_TYPE_PING {
        if payload.len() >= 8 {
            let sent_ns = u64::from_le_bytes(payload[..8].try_into().unwrap_or([0; 8]));
            let now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let rtt_ms = (now_ns.saturating_sub(sent_ns) / 1_000_000) as u32;
            let _ = rx.event_tx.send(VoiceEvent::PingMeasured(rtt_ms));
            return Datagram::Ping(rtt_ms);
        }
        return Datagram::Other;
    }
    if key == *rx.self_key {
        // Ignore our own reflected audio packets
        return Datagram::Other;
    }
    let is_whisper = packet_type == PACKET_TYPE_WHISPER_AUDIO
        || packet_type == PACKET_TYPE_WHISPER_AUDIO_SEALED;
    let is_voice = packet_type == PACKET_TYPE_AUDIO
        || packet_type == PACKET_TYPE_AUDIO_SEALED
        || is_whisper;
    let is_stream = packet_type == PACKET_TYPE_STREAM_AUDIO || packet_type == PACKET_TYPE_STREAM_AUDIO_SEALED;
    if !is_voice && !is_stream {
        return Datagram::Other;
    }
    let kind = if is_whisper {
        Kind::Whisper
    } else if is_voice {
        Kind::Voice
    } else {
        Kind::StreamAudio
    };
    let sealed_type = if is_whisper {
        PACKET_TYPE_WHISPER_AUDIO_SEALED
    } else if is_voice {
        PACKET_TYPE_AUDIO_SEALED
    } else {
        PACKET_TYPE_STREAM_AUDIO_SEALED
    };
    let opened: Option<std::ops::Range<usize>> = match (rx.ring, packet_type == sealed_type) {
        (Some(r), true) => key_str(&key)
            .and_then(|name| frame_crypto::open_audio_in_place(&r.load(), kind, name, sequence, payload)),
        (None, false) => Some(0..payload.len()),
        _ => None,
    };
    let Some(opened) = opened else { return Datagram::Other };
    let opened = &mut payload[opened];

    if is_stream {
        // Only for streams we're watching. The community relay fans
        // STREAM_AUDIO out to watchers only, so stop-watching silenced it
        // at the source; a P2P peer sends it unconditionally, so gate here —
        // otherwise the share keeps playing after you stop watching (and
        // again when they restart it).
        if !key_str(&key).is_some_and(super::is_watched) {
            return Datagram::Other;
        }
    }

    let now = clock();
    let inserted = !remote_peers.contains_key(&key);
    if inserted {
        log::info!(
            "[pipeline] New remote peer '{}' detected (type={}, seq={}, payload={}B)",
            key_name(&key), packet_type, sequence, payload_size
        );
    }
    let peer = remote_peers
        .entry(key)
        .or_insert_with(|| PeerAudio::new(key_name(&key), rx.output_rate, now));
    peer.last_packet_time = now;

    if is_voice {
        if opened.len() > 1 {
            // Stamp FLAG_WHISPER strictly from the authenticated packet type so a peer
            // can never spoof the purple whisper ring on normal AUDIO packets.
            if is_whisper {
                opened[0] |= FLAG_WHISPER;
            } else {
                opened[0] &= !FLAG_WHISPER;
            }
        }
        let (flags, opus_data) = if opened.len() > 1 {
            (opened[0], &opened[1..])
        } else {
            (if is_whisper { FLAG_WHISPER } else { 0u8 }, &opened[..])
        };
        // Emit mute/deafen only on an actual change — these flags ride every
        // audio packet (~50/s per talking peer) but almost never change, so
        // forwarding each to the JS event bridge floods the IPC channel for
        // nothing.
        let peer_muted = flags & FLAG_MUTED != 0;
        let peer_deafened = flags & FLAG_DEAFENED != 0;
        if peer.last_reported_state != Some((peer_muted, peer_deafened)) {
            peer.last_reported_state = Some((peer_muted, peer_deafened));
            let _ = rx.event_tx.send(VoiceEvent::UserStateChanged(peer.name.clone(), peer_muted, peer_deafened));
        }
        let is_silence = flags & FLAG_SILENCE != 0;
        let peer_stereo = flags & FLAG_STEREO != 0;
        let peer_no_clip = flags & FLAG_NO_CLIP != 0;
        if !is_whisper {
            if let Ok(peer_uid) = peer.name.parse::<i64>() {
                super::clip::recorder().record_peer_voice(
                    peer_uid,
                    sequence,
                    opus_data,
                    peer_stereo,
                    is_silence,
                    peer_no_clip,
                );
            }
        }
        if peer.set_wire_stereo(peer_stereo) {
            let _ = rx.event_tx.send(VoiceEvent::PeerStudioMode(peer.name.clone(), peer_stereo));
        }
        // The flags byte stays with the Opus payload in the jitter buffer: the
        // drain decodes each packet with the decoder of its own format, in play
        // order (Studio Mode switched mid-stream: audit 2, C-21).
        if opened.len() > 1 {
            peer.voice_jitter.push_slice_at(sequence, opened, clock(), is_silence);
        } else {
            let mut flagged = [0u8; 2];
            flagged[0] = if is_whisper { FLAG_WHISPER } else { 0 };
            flagged[1..1 + opus_data.len()].copy_from_slice(opus_data);
            peer.voice_jitter.push_slice_at(sequence, &flagged[..1 + opus_data.len()], clock(), is_silence);
        }
        peer.voice_underrun_logged = false;
    } else {
        if peer.stream_audio_decoder.is_none() {
            peer.stream_audio_decoder = super::codec::StereoOpusDecoder::new().ok();
            // Stream audio is continuous and rarely quiet, so the
            // quiet-frame-first trim may never find a frame to drop; cap the
            // backlog tightly (splice past +60ms over target) so it stays in
            // step with the immediately-painted video. Voice keeps the
            // default.
            peer.stream_jitter.set_hard_excess(3);
        }
        // Straight into the jitter buffer on every platform. The Linux-only
        // 1s A/V-sync hold queue that used to sit here compensated for the
        // Tauri-era MSE video buffer; with WebCodecs video painting
        // immediately it had become a pure audio-behind-video lag (see
        // peer.rs).
        super::clip::recorder().record_watched_stream_audio(&peer.name, sequence, opened);
        peer.stream_jitter.push_slice_at(sequence, opened, clock(), false);
    }
    if inserted { Datagram::NewPeer } else { Datagram::Other }
}

const STALE_PEER_TIMEOUT: Duration = Duration::from_secs(5);

/// Drop remote peers with no packet for more than 5 s, clearing any speaking
/// or Studio Mode state they left reported.
pub(crate) fn remove_stale_peers(
    peers: &mut HashMap<PeerKey, PeerAudio>,
    now: Instant,
    event_tx: &std::sync::mpsc::Sender<VoiceEvent>,
) -> bool {
    let mut to_remove: Vec<PeerKey> = Vec::new();
    for (key, peer) in peers.iter() {
        if now.saturating_duration_since(peer.last_packet_time) > STALE_PEER_TIMEOUT {
            to_remove.push(*key);
        }
    }
    let had_removals = !to_remove.is_empty();
    for key in to_remove {
        if let Some(mut peer) = peers.remove(&key) {
            // Emit speaking-stopped if they were still marked speaking
            if peer.speaking.is_speaking() {
                peer.speaking.reset();
                let _ = event_tx.send(VoiceEvent::SpeakingChanged(peer.name.clone(), false));
            }
            if peer.reported_whispering {
                peer.reported_whispering = false;
                let _ = event_tx.send(VoiceEvent::WhisperingChanged(peer.name.clone(), false));
            }
            if peer.is_wire_stereo() {
                let _ = event_tx.send(VoiceEvent::PeerStudioMode(peer.name, false));
            }
        }
    }
    had_removals
}

/// "Ignore spatial position for Studio Mode" in an engine until the client's
/// saved choice reaches it (a6): the setting's own default, so a Studio sender
/// heard before then is heard as a new profile would hear them.
pub(crate) const SPATIAL_IGNORE_STUDIO_DEFAULT: bool = true;

/// What `drain_peer_voice` needs from the pipeline (section 4b).
pub(crate) struct VoiceDrain<'a> {
    pub now: Instant,
    /// Decode when the peer's ring is below `low_water` (the device pulls
    /// it); else on the 20 ms clock (no output, or deafened).
    pub ring_paced: bool,
    pub low_water: usize,
    pub prime: usize,
    pub deafened: bool,
    /// Master voice output volume (0.0..=2.0, default 1.0).
    pub output_volume: f32,
    pub user_volumes: &'a HashMap<String, f32>,
    /// Binaural 2D spatial audio enabled on the listener side.
    pub spatial_enabled: bool,
    /// Ignore spatial position for Studio Mode (stereo) senders (a6).
    pub spatial_ignore_studio: bool,
    /// Per-peer 2D coordinates `[x, y]` in unit disc (keyed by peer uid string).
    pub spatial_positions: Option<&'a HashMap<String, [f32; 2]>>,
    pub event_tx: &'a std::sync::mpsc::Sender<VoiceEvent>,
    pub dump: Option<&'a mut AudioDump>,
}

/// Decode a peer's due voice frames into its ring (section 4b). Allocates
/// nothing in steady state: payload buffers go back to the jitter buffer.
pub(crate) fn drain_peer_voice(peer: &mut PeerAudio, cx: &mut VoiceDrain<'_>) {
    // Studio Mode (the talker's) or Spatial Audio (ours) switched: the next
    // frame is played the old way and faded out, the change is made once the
    // ring has played it, and the frame after it fades in (peer.rs
    // `layout_step`; audit 2, C-21, C-28).
    let next_stereo = peer.voice_jitter.peek_next().map(|d| packet_stereo(d));
    let next_format_stereo = next_stereo.unwrap_or(peer.decoder_stereo());
    let spatial_wanted = cx.spatial_enabled && !(cx.spatial_ignore_studio && next_format_stereo);
    let layout = peer.layout_step(next_stereo, spatial_wanted, cx.ring_paced, cx.now);
    if layout == LayoutStep::Wait {
        return;
    }
    let fade_out = layout == LayoutStep::FadeOutNext;
    // The talker's format changes at the next packet, and the frame before it
    // went out unfaded: the old decoder's concealment, faded out, ends the old
    // stream (the packet stays for the new decoder).
    let conceal_out = fade_out && next_stereo.is_some_and(|s| s != peer.decoder_stereo());
    let spatial = peer.ring_spatial();
    let spatial_target = cx
        .spatial_positions
        .and_then(|m| m.get(peer.name.as_str()).copied())
        .unwrap_or([0.0, 0.52]);
    let drain_now = cx.now;
    let frame_dur = Duration::from_millis(20);
    let voice_ring_paced = cx.ring_paced;
    let voice_low_water = cx.low_water;
    peer.voice_jitter.set_prime_frames(if voice_ring_paced { cx.prime } else { 0 });
    let mut produced = 0usize;
    loop {
        let due = if voice_ring_paced {
            peer.ring_frames() < voice_low_water
        } else {
            drain_now.duration_since(peer.voice_drain_time) >= frame_dur
        };
        if !due || produced >= MAX_FRAMES_PER_TICK { break; }
        if !voice_ring_paced { peer.voice_drain_time += frame_dur; }

        let frame = if conceal_out { Frame::Expand } else { peer.voice_jitter.drain() };
        if let Some(d) = cx.dump.as_deref_mut() {
            match &frame {
                Frame::Expand => d.event(&format!("{} EXPAND (plc) ring={} tgt={}", peer.name, peer.ring_len(), peer.voice_jitter.target())),
                Frame::Lost => d.event(&format!("{} LOST (fec/plc) jb={}", peer.name, peer.voice_jitter.len())),
                Frame::Idle if !peer.onset_pending => d.event(&format!("{} idle ring={} under={}", peer.name, peer.ring_len(), peer.voice_jitter.underruns)),
                _ => {}
            }
        }
        if frame == Frame::Idle {
            if !peer.onset_pending {
                // First idle tick after audio: play out the
                // resampler's remainder so the tail ends cleanly.
                peer.flush_tail();
            }
            peer.onset_pending = true;
            peer.concealed_level = 1.0; // what comes next fades in from silence
            // Nothing to play: cold, the sender paused (gate tail /
            // keepalive), or an underrun's PLC expansion ran out.
            if !peer.voice_underrun_logged && peer.voice_jitter.underruns > 0 {
                log::debug!("[pipeline] Voice idle for peer '{}' (underruns={}, expand={}, tgt={})",
                    peer.name, peer.voice_jitter.underruns, peer.voice_jitter.expand_frames, peer.voice_jitter.target());
                peer.voice_underrun_logged = true;
            }
            // Feed the speaking detector a silent tick at frame
            // cadence so the ring clears instead of sticking lit —
            // a silence-gated sender no longer streams low-RMS
            // frames to clear it for us.
            if drain_now.duration_since(peer.last_silent_tick) >= frame_dur {
                peer.last_silent_tick = drain_now;
                if let Some(state) = peer.speaking.process_threshold(false) {
                    let _ = cx.event_tx.send(VoiceEvent::SpeakingChanged(peer.name.clone(), state));
                }
                if !peer.speaking.is_speaking() && peer.reported_whispering {
                    peer.reported_whispering = false;
                    let _ = cx.event_tx.send(VoiceEvent::WhisperingChanged(peer.name.clone(), false));
                }
            }
            if !voice_ring_paced { peer.voice_drain_time = drain_now; }
            break;
        }
        produced += 1;
        if peer.decoder_stereo() {
            let Some(ref mut stereo_dec) = peer.stereo_decoder else {
                if let Frame::Packet(data) = frame {
                    peer.voice_jitter.recycle(data);
                }
                continue;
            };
            let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
            let decode_ok = match &frame {
                Frame::Packet(data) => stereo_dec.decode(opus_of(data), &mut pcm).is_ok(),
                Frame::Lost => {
                    if let Some(next_data) = peer.voice_jitter.peek_next() {
                        stereo_dec.decode_fec(opus_of(next_data), &mut pcm).is_ok()
                    } else {
                        stereo_dec.decode(&[], &mut pcm).is_ok()
                    }
                }
                Frame::Expand => stereo_dec.decode(&[], &mut pcm).is_ok(),
                Frame::Idle => unreachable!(),
            };
            let was_packet = matches!(frame, Frame::Packet(_));
            let was_expand = frame == Frame::Expand && !conceal_out;
            if let Frame::Packet(data) = frame {
                peer.last_frame_whisper = data.first().is_some_and(|f| f & FLAG_WHISPER != 0);
                peer.voice_jitter.recycle(data);
            }
            if !decode_ok {
                continue;
            }
            // The last packet of this format: the next one is the other's.
            let fade_this = fade_out || (was_packet && format_ends(peer));
            if was_packet
                && !peer.voice_jitter.last_was_silence()
                && peer.voice_jitter.next_is_silence() == Some(true)
            {
                let n = FRAME_SIZE as f32;
                for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = 1.0 - i as f32 / n;
                    pair[0] = (pair[0] as f32 * g) as i16;
                    pair[1] = (pair[1] as f32 * g) as i16;
                }
                peer.talkspurt_faded = true;
            } else if was_packet && peer.voice_jitter.last_was_silence() {
                if peer.talkspurt_faded {
                    pcm = [0i16; STEREO_FRAME_SAMPLES];
                }
            } else if was_packet {
                peer.talkspurt_faded = false;
            }
            if was_expand {
                let level = |k: f32| (1.0 - k / (super::jitter::MAX_EXPAND_FRAMES as f32 + 1.0)).powi(2);
                let k = peer.voice_jitter.expand_index() as f32;
                let (from, to) = (level(k - 1.0), level(k));
                let n = FRAME_SIZE as f32;
                for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = from + (to - from) * ((i + 1) as f32 / n);
                    pair[0] = (pair[0] as f32 * g) as i16;
                    pair[1] = (pair[1] as f32 * g) as i16;
                }
                peer.concealed_level = to;
            } else if !conceal_out && peer.concealed_level < 1.0 {
                let from = peer.concealed_level;
                peer.concealed_level = 1.0;
                let n = FRAME_SIZE as f32;
                for (i, pair) in pcm.chunks_exact_mut(2).enumerate() {
                    let g = from + (1.0 - from) * ((i + 1) as f32 / n);
                    pair[0] = (pair[0] as f32 * g) as i16;
                    pair[1] = (pair[1] as f32 * g) as i16;
                }
            } else if conceal_out && peer.concealed_level < 1.0 {
                // A concealment was running: the frame that ends this format
                // goes on from the level it had reached (then fades out).
                let g = peer.concealed_level;
                for s in pcm.iter_mut() {
                    *s = (*s as f32 * g) as i16;
                }
            }
            let rms_db = capture_chain::rms_db(&pcm);
            let user_gain = cx.user_volumes.get(peer.name.as_str()).copied().unwrap_or(1.0);
            let effective_db = if user_gain > 1.0 { rms_db + 20.0 * user_gain.log10() } else { rms_db };
            let peer_transmitting = !peer.voice_jitter.last_was_silence();
            if let Some(state) = peer.speaking.process_transmitted(peer_transmitting, effective_db) {
                let _ = cx.event_tx.send(VoiceEvent::SpeakingChanged(peer.name.clone(), state));
            }
            let now_whisper = peer.speaking.is_speaking() && peer.last_frame_whisper;
            if now_whisper != peer.reported_whispering {
                peer.reported_whispering = now_whisper;
                let _ = cx.event_tx.send(VoiceEvent::WhisperingChanged(peer.name.clone(), now_whisper));
            }
            if !fade_this && peer.voice_jitter.should_drop_excess(rms_db < -45.0) {
                if !peer.voice_cut_held {
                    peer.voice_cut_stereo = pcm;
                    peer.voice_cut_held = true;
                }
                if !voice_ring_paced {
                    peer.voice_drain_time -= frame_dur;
                }
                continue;
            }
            if !cx.deafened {
                if peer.voice_cut_held && !(peer.onset_pending && peer.ring_len() == 0) {
                    crossfade_in(&peer.voice_cut_stereo, &mut pcm, 2);
                }
                peer.voice_cut_held = false;
                let gain = cx.user_volumes.get(peer.name.as_str()).copied().unwrap_or(1.0) * cx.output_volume;
                let mut f32_frame = [0.0f32; STEREO_FRAME_SAMPLES];
                let from = peer.played_gain.unwrap_or(gain);
                peer.played_gain = Some(gain);
                if from == gain {
                    for (i, &s) in pcm.iter().enumerate() {
                        f32_frame[i] = (s as f32 / 32768.0) * gain;
                    }
                } else {
                    let n = FRAME_SIZE as f32;
                    for (i, (dst, src)) in f32_frame.chunks_exact_mut(2).zip(pcm.chunks_exact(2)).enumerate() {
                        let g = from + (gain - from) * ((i + 1) as f32 / n);
                        dst[0] = (src[0] as f32 / 32768.0) * g;
                        dst[1] = (src[1] as f32 / 32768.0) * g;
                    }
                }
                if peer.onset_pending && peer.ring_len() == 0 {
                    const FADE: usize = 960;
                    for (i, pair) in f32_frame.chunks_exact_mut(2).take(FADE).enumerate() {
                        let g = i as f32 / FADE as f32;
                        pair[0] *= g;
                        pair[1] *= g;
                    }
                }
                peer.onset_pending = false;
                if fade_this {
                    fade_out_frame(&mut f32_frame, 2);
                }
                if spatial {
                    peer.spatial.process_stereo_folded_in_place(&mut f32_frame, spatial_target);
                }
                peer.push_stereo_voice_frame(&f32_frame);
                if fade_this {
                    // Played out the old way: the change waits for it.
                    peer.end_faded();
                    break;
                }
            } else {
                peer.onset_pending = true;
                peer.voice_cut_held = false;
            }
            continue;
        }
        let mut pcm = [0i16; FRAME_SIZE];
        let decode_ok = match &frame {
            Frame::Packet(data) => peer.decoder.decode(opus_of(data), &mut pcm).is_ok(),
            Frame::Lost => {
                // Packet lost with later frames buffered — try FEC
                // from the next packet, else plain PLC.
                if let Some(next_data) = peer.voice_jitter.peek_next() {
                    peer.decoder.decode_fec(opus_of(next_data), &mut pcm).is_ok()
                } else {
                    peer.decoder.decode(&[], &mut pcm).is_ok()
                }
            }
            // Ran dry mid-talkspurt: conceal while the late packet
            // lands (bounded by the jitter buffer).
            Frame::Expand => peer.decoder.decode(&[], &mut pcm).is_ok(),
            Frame::Idle => unreachable!(),
        };
        let was_packet = matches!(frame, Frame::Packet(_));
        let was_expand = frame == Frame::Expand && !conceal_out;
        if let Frame::Packet(data) = frame {
            peer.last_frame_whisper = data.first().is_some_and(|f| f & FLAG_WHISPER != 0);
            peer.voice_jitter.recycle(data);
        }
        if !decode_ok { continue; }
        // The last packet of this format: the next one is the other's.
        let fade_this = fade_out || (was_packet && format_ends(peer));
        // Last voice frame before the sender's gate closed (the next
        // buffered packet is a flagged tail frame): fade it out over
        // the frame. Senders from 0.7.5 fade their own tail, but a
        // 0.7.4 sender follows its noise floor with a hard zero frame
        // — audible as a tick after the person stops, especially on a
        // boosted peer — and this smooths it on the listening side.
        if was_packet
            && !peer.voice_jitter.last_was_silence()
            && peer.voice_jitter.next_is_silence() == Some(true)
        {
            let n = pcm.len() as f32;
            for (i, s) in pcm.iter_mut().enumerate() {
                *s = (*s as f32 * (1.0 - i as f32 / n)) as i16;
            }
            peer.talkspurt_faded = true;
            if let Some(d) = cx.dump.as_deref_mut() {
                d.event(&format!("{} last voice frame (fade-out)", peer.name));
            }
        } else if was_packet && peer.voice_jitter.last_was_silence() {
            // A flagged frame (the sender's fade tail, or a keepalive) after
            // a last voice frame we faded to silence ourselves: the talkspurt
            // has ended here, so it plays as silence. Played as sent, the
            // tail (the sender's signal fading from full level) jumped back
            // up out of our silence: a click when the gate closed mid-sound
            // (a push-to-talk release, a mute).
            if peer.talkspurt_faded {
                pcm = [0i16; FRAME_SIZE];
            }
        } else if was_packet {
            peer.talkspurt_faded = false;
        }
        // Fade PLC expansion to silence across the episode: Opus PLC
        // alone keeps a voiced tail pitch-repeating at useful level for
        // 100ms+, which — when a pre-0.7.4 sender simply stops — is
        // heard as a short buzz/tick after the person stops talking.
        // A late packet that resumes playback comes back at full
        // level; Opus smooths that join itself.
        // Each frame of the episode ramps from the level the one before it
        // ended at down to its own: one gain per frame would step at every
        // frame boundary (30 % of the wave's value at the first).
        if was_expand {
            let level = |k: f32| (1.0 - k / (super::jitter::MAX_EXPAND_FRAMES as f32 + 1.0)).powi(2);
            let k = peer.voice_jitter.expand_index() as f32;
            let (from, to) = (level(k - 1.0), level(k));
            let n = pcm.len() as f32;
            for (i, s) in pcm.iter_mut().enumerate() {
                let g = from + (to - from) * ((i + 1) as f32 / n);
                *s = (*s as f32 * g) as i16;
            }
            peer.concealed_level = to;
        } else if !conceal_out && peer.concealed_level < 1.0 {
            // The late packet came: playback resumes from the level the
            // concealment had faded to, back up across this frame. At full
            // level straight after a faded frame it stepped by the
            // difference.
            let from = peer.concealed_level;
            peer.concealed_level = 1.0;
            let n = pcm.len() as f32;
            for (i, s) in pcm.iter_mut().enumerate() {
                let g = from + (1.0 - from) * ((i + 1) as f32 / n);
                *s = (*s as f32 * g) as i16;
            }
        } else if conceal_out && peer.concealed_level < 1.0 {
            // A concealment was running when the talker's format changed
            // (their packets stopped for a moment, and the first to come is
            // in the other format): the frame that ends the old format goes
            // on from the level the concealment had reached, then fades out.
            // From full level it stepped up by the difference (audit 2, C-21).
            let g = peer.concealed_level;
            for s in pcm.iter_mut() {
                *s = (*s as f32 * g) as i16;
            }
        }

        let rms_db = capture_chain::rms_db(&pcm);
        let user_gain = cx.user_volumes.get(peer.name.as_str()).copied().unwrap_or(1.0);
        let effective_db = if user_gain > 1.0 { rms_db + 20.0 * user_gain.log10() } else { rms_db };
        let peer_transmitting = !peer.voice_jitter.last_was_silence();
        if let Some(state) = peer.speaking.process_transmitted(peer_transmitting, effective_db) {
            let _ = cx.event_tx.send(VoiceEvent::SpeakingChanged(peer.name.clone(), state));
        }
        let now_whisper = peer.speaking.is_speaking() && peer.last_frame_whisper;
        if now_whisper != peer.reported_whispering {
            peer.reported_whispering = now_whisper;
            let _ = cx.event_tx.send(VoiceEvent::WhisperingChanged(peer.name.clone(), now_whisper));
        }
        // Latency trim: over target, drop quiet frames (decoded, so
        // the decoder state stays continuous) instead of playing them.
        if !fade_this && peer.voice_jitter.should_drop_excess(rms_db < -45.0) {
            if let Some(d) = cx.dump.as_deref_mut() {
                d.event(&format!("{} DROP excess={} rms={:.0}dB", peer.name, peer.voice_jitter.excess(), rms_db));
            }
            // Kept (the first of a run) for the crossfade into the next
            // played frame: see `crossfade_in`.
            if !peer.voice_cut_held {
                peer.voice_cut = pcm;
                peer.voice_cut_held = true;
            }
            if !voice_ring_paced { peer.voice_drain_time -= frame_dur; }
            continue;
        }
        if !cx.deafened {
            // Frames were cut before this one to catch up: it starts as a
            // crossfade out of the first of them (unless it starts playback
            // anyway and fades in below).
            if peer.voice_cut_held && !(peer.onset_pending && peer.ring_len() == 0) {
                crossfade_in(&peer.voice_cut, &mut pcm, 1);
            }
            peer.voice_cut_held = false;
            let gain = cx.user_volumes.get(peer.name.as_str()).copied().unwrap_or(1.0) * cx.output_volume;
            let mut f32_frame = [0.0f32; FRAME_SIZE];
            // A changed volume ramps across this frame from the gain the
            // last one was played at: a step at the frame boundary is a click
            // per change ("zipper" noise while the slider is dragged).
            let from = peer.played_gain.unwrap_or(gain);
            peer.played_gain = Some(gain);
            if from == gain {
                for (i, &s) in pcm.iter().enumerate() {
                    f32_frame[i] = (s as f32 / 32768.0) * gain;
                }
            } else {
                let n = FRAME_SIZE as f32;
                for (i, &s) in pcm.iter().enumerate() {
                    let g = from + (gain - from) * ((i + 1) as f32 / n);
                    f32_frame[i] = (s as f32 / 32768.0) * g;
                }
            }
            // Talkspurt onset into an empty ring: the sender's VAD
            // gate opened on a 20ms frame boundary, so the waveform
            // can start anywhere — and a 0.7.4 sender's first frame
            // is already mid-attack. Ramp the whole first frame so
            // the listener never gets a step (or an 8ms click-length
            // ramp) out of digital silence. Senders from 0.7.5 send a
            // pre-roll frame first, so this only shapes quiet audio.
            if peer.onset_pending && peer.ring_len() == 0 {
                const FADE: usize = 960; // 20ms @ 48kHz — the whole first frame
                for (i, s) in f32_frame.iter_mut().take(FADE).enumerate() {
                    *s *= i as f32 / FADE as f32;
                }
                if let Some(d) = cx.dump.as_deref_mut() {
                    d.event(&format!("{} onset (fade-in) tgt={} jb={}", peer.name, peer.voice_jitter.target(), peer.voice_jitter.len()));
                }
            }
            peer.onset_pending = false;
            if fade_this {
                fade_out_frame(&mut f32_frame, 1);
            }
            if let Some(d) = cx.dump.as_deref_mut() {
                d.peer_frame(&peer.name, &f32_frame);
            }
            if spatial {
                let mut stereo_frame = [0.0f32; STEREO_FRAME_SAMPLES];
                peer.spatial.process_mono_to_stereo(&f32_frame, spatial_target, &mut stereo_frame);
                peer.push_stereo_voice_frame(&stereo_frame);
            } else {
                peer.push_voice_frame(&f32_frame);
            }
            if fade_this {
                // Played out the old way: the change waits for it.
                peer.end_faded();
                break;
            }
        } else {
            // Nothing is played while deafened: the first frame after it
            // starts playback again and fades in like a talkspurt's first
            // (the peer may be mid-word).
            peer.onset_pending = true;
            peer.voice_cut_held = false;
        }
    }
}

/// A voice packet as the jitter buffer holds it: the flags byte, then Opus.
#[inline]
fn opus_of(stored: &[u8]) -> &[u8] {
    stored.get(1..).unwrap_or(&[])
}

/// The stored packet is Studio Mode's stereo Opus.
#[inline]
fn packet_stereo(stored: &[u8]) -> bool {
    stored.first().is_some_and(|f| f & FLAG_STEREO != 0)
}

/// The packet just decoded was the last of its format: the next one buffered
/// is the other's (the talker switched Studio Mode).
fn format_ends(peer: &PeerAudio) -> bool {
    peer.voice_jitter.peek_next().is_some_and(|d| packet_stereo(d) != peer.decoder_stereo())
}

/// `frame` (interleaved, `channels` per frame) faded out across it, to silence
/// at its end: the last frame played before a peer's layout changes.
pub(crate) fn fade_out_frame(frame: &mut [f32], channels: usize) {
    let n = (frame.len() / channels) as f32;
    for (i, f) in frame.chunks_exact_mut(channels).enumerate() {
        let g = 1.0 - (i + 1) as f32 / n;
        for s in f.iter_mut() {
            *s *= g;
        }
    }
}

/// Start `pcm` (interleaved) as a 10 ms crossfade out of `cut`, the frame
/// that was dropped before it: `cut` continues the last played frame, so the
/// wave stays whole across the dropped audio.
pub(crate) fn crossfade_in(cut: &[i16], pcm: &mut [i16], channels: usize) {
    const XFADE: usize = 480; // 10 ms at 48 kHz
    for i in 0..XFADE {
        let w = (i + 1) as f32 / XFADE as f32;
        for c in 0..channels {
            let k = i * channels + c;
            pcm[k] = (cut[k] as f32 * (1.0 - w) + pcm[k] as f32 * w) as i16;
        }
    }
}

/// The stream-audio playback resampler (48 kHz stereo → the device that
/// plays stream audio) with its buffers.
pub(crate) struct StreamOut {
    /// None when that device runs at 48 kHz.
    resampler: Option<rubato::SincFixedOut<f64>>,
    accum_l: Vec<f64>,
    accum_r: Vec<f64>,
    // Reusable resampler input/output buffers (zero per-frame allocations).
    scratch_l: Vec<f64>,
    scratch_r: Vec<f64>,
    resamp_out: Vec<Vec<f64>>,
    /// The stream ring was emptied (a device switch): the next frame played
    /// starts playback again and fades in.
    restart: bool,
    /// The 20 ms clock the mix is made on when nothing pulls the stream ring
    /// (no device plays stream audio): one clock for every watched stream,
    /// as there is one ring.
    drain_time: Instant,
    /// Last applied viewer stream volume (`None` before first slot): changes
    /// ramp smoothly across each 20 ms slot so dragging the slider or muting
    /// never clicks.
    played_volume: Option<f32>,
    /// Zero-latency stereo-linked peak limiter for boosted streams and 2+
    /// watched streams summing past full scale.
    limiter: super::audio_device::PeakLimiter,
    /// The ring's layout (interleaved L, R when true): what the mix is pushed
    /// in. The devices read it from the shared flag, which only
    /// `layout_step` changes, under the ring's consumer lock, on an empty
    /// ring (audit 2, C-44: the flag followed "Stereo stream audio" at once,
    /// so what the ring held was read in the other layout, and an odd number
    /// of mono samples left in it swapped left and right for good).
    ring_stereo: bool,
    /// "Stereo stream audio" as the user has it; the ring follows.
    want_stereo: bool,
    /// Waiting since then for the ring to play out before it changes layout.
    layout_wait_since: Option<Instant>,
    /// The next slot is the last in the old layout: faded out (`drain_streams`).
    fade_next: bool,
    /// It was made: the ring plays out.
    faded: bool,
}

/// What the stream ring is: its producer, its consumer (the devices' end,
/// taken to change its layout) and its layout flag.
pub(crate) struct StreamRing<'a> {
    pub prod: &'a std::sync::Mutex<ringbuf::HeapProd<f32>>,
    pub cons: &'a std::sync::Mutex<ringbuf::HeapCons<f32>>,
    pub stereo: &'a AtomicBool,
}

/// What a stream layout change does now (as `LayoutStep` for a voice ring).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamLayoutStep {
    /// In the wanted layout: mix.
    Ready,
    /// Mix one slot more in the old layout, faded out.
    FadeOutNext,
    /// The faded slot is still in the ring: nothing goes in.
    Wait,
}

impl StreamOut {
    pub fn new(rate: u32) -> Self {
        let mut s = StreamOut {
            resampler: None,
            accum_l: Vec::new(),
            accum_r: Vec::new(),
            scratch_l: Vec::new(),
            scratch_r: Vec::new(),
            resamp_out: Vec::new(),
            restart: false,
            drain_time: Instant::now(),
            played_volume: None,
            limiter: super::audio_device::PeakLimiter::new(SAMPLE_RATE),
            ring_stereo: true,
            want_stereo: true,
            layout_wait_since: None,
            fade_next: false,
            faded: false,
        };
        if rate != SAMPLE_RATE {
            log::info!("[pipeline] Playback stream resampler: {}Hz → {}Hz (stereo)", SAMPLE_RATE, rate);
        }
        s.set_rate(rate);
        s
    }

    /// The device's rate (a new device): a fresh resampler.
    pub fn set_rate(&mut self, rate: u32) {
        self.resampler = if rate == SAMPLE_RATE { None } else { Some(make_sinc_resampler(SAMPLE_RATE, rate, 480, 2)) };
        self.resamp_out = self.resampler.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default();
        self.limiter.reset();
    }

    /// The stream ring was emptied with what is buffered here: playback
    /// starts over.
    pub fn clear_accum(&mut self) {
        self.accum_l.clear();
        self.accum_r.clear();
        self.limiter.reset();
        self.restart = true;
    }

    /// "Stereo stream audio" switched: the ring follows (`layout_step`).
    pub(crate) fn set_stereo_wanted(&mut self, stereo: bool) {
        self.want_stereo = stereo;
    }

    /// The ring's layout now.
    pub(crate) fn ring_stereo(&self) -> bool {
        self.ring_stereo
    }

    /// The stream ring's first question each tick: is it laid out as wanted?
    /// A change waits for what it holds to fade out and play: the next slot
    /// is mixed in the old layout and faded out (`FadeOutNext`), nothing goes
    /// in until the ring has played it (`Wait`), then the ring changes, empty,
    /// under its consumer lock, and the next slot fades in. With nothing
    /// pulling the ring, with it empty already, or after 150 ms (a device
    /// that stopped calling back) the change is made at once.
    pub(crate) fn layout_step(&mut self, now: Instant, ring_paced: bool, ring: &StreamRing<'_>) -> StreamLayoutStep {
        if self.want_stereo == self.ring_stereo {
            self.layout_wait_since = None;
            self.fade_next = false;
            self.faded = false;
            return StreamLayoutStep::Ready;
        }
        let since = *self.layout_wait_since.get_or_insert(now);
        let held = ring.prod.lock().map(|p| p.occupied_len()).unwrap_or(0);
        if !ring_paced || held == 0 || now.duration_since(since) >= STREAM_LAYOUT_WAIT_LIMIT {
            if let Ok(mut cons) = ring.cons.lock() {
                while cons.try_pop().is_some() {}
                ring.stereo.store(self.want_stereo, Ordering::Release);
            } else {
                ring.stereo.store(self.want_stereo, Ordering::Release);
            }
            self.ring_stereo = self.want_stereo;
            self.accum_l.clear();
            self.accum_r.clear();
            if let Some(r) = self.resampler.as_mut() {
                r.reset();
            }
            self.limiter.reset();
            // The next slot starts playback again: faded in.
            self.restart = true;
            self.layout_wait_since = None;
            self.fade_next = false;
            self.faded = false;
            return StreamLayoutStep::Ready;
        }
        if self.faded {
            StreamLayoutStep::Wait
        } else {
            self.fade_next = true;
            StreamLayoutStep::FadeOutNext
        }
    }

    /// The faded-out slot's remainder in the resampler's accumulator, pushed
    /// through it (zero-padded), so the fade plays whole.
    fn flush(&mut self, stereo: bool, prod: &std::sync::Mutex<ringbuf::HeapProd<f32>>) {
        let Some(resampler) = self.resampler.as_mut() else { return };
        if self.accum_l.is_empty() {
            return;
        }
        let needed = resampler.input_frames_next();
        self.accum_l.resize(needed, 0.0);
        self.accum_r.resize(needed, 0.0);
        self.scratch_l.clear();
        self.scratch_l.extend(self.accum_l.drain(..));
        self.scratch_r.clear();
        self.scratch_r.extend(self.accum_r.drain(..));
        if let Ok((_, frames)) = resampler.process_into_buffer(&[&self.scratch_l, &self.scratch_r], &mut self.resamp_out, None) {
            if let Ok(mut prod) = prod.lock() {
                push_resampled(&mut prod, &self.resamp_out, frames, stereo);
            }
        }
    }
}

/// How long a stream layout change waits for the ring to play out.
const STREAM_LAYOUT_WAIT_LIMIT: Duration = Duration::from_millis(150);

/// One resampled chunk into the f32 stream ring: interleaved pairs (each pushed
/// whole, so a device never reads half of one) or their mono mix.
fn push_resampled(prod: &mut ringbuf::HeapProd<f32>, res: &[Vec<f64>], frames: usize, stereo: bool) {
    let len = frames.min(res[0].len()).min(res[1].len());
    for i in 0..len {
        let sl = res[0][i];
        let sr = res[1][i];
        let l = if sl.is_finite() { (sl as f32).clamp(-1.0, 1.0) } else { 0.0 };
        let r = if sr.is_finite() { (sr as f32).clamp(-1.0, 1.0) } else { 0.0 };
        if stereo {
            if prod.vacant_len() >= 2 {
                prod.push_slice(&[l, r]);
            }
        } else {
            let _ = prod.try_push((l + r) * 0.5);
        }
    }
}

/// What the loop's stream half needs (`stream_tick`).
pub(crate) struct StreamTick {
    pub now: Instant,
    /// A device pulls the stream ring (else the mix runs on the 20 ms clock).
    pub ring_paced: bool,
    /// Its observed pull (0: not yet), and its rate.
    pub pull_frames: usize,
    pub rate: u32,
    pub volume: f32,
    pub any_remote_speaking: bool,
}

/// Section 4b's stream half: the ring's layout follows "Stereo stream audio"
/// (`StreamOut::layout_step`), then every watched stream's audio is mixed
/// into it, paced by the ring in its layout.
pub(crate) fn stream_tick(
    peers: &mut HashMap<PeerKey, PeerAudio>,
    out: &mut StreamOut,
    ring: &StreamRing<'_>,
    t: &StreamTick,
    ducker: &mut StreamDucker,
) {
    if out.layout_step(t.now, t.ring_paced, ring) == StreamLayoutStep::Wait {
        return;
    }
    let stereo = out.ring_stereo();
    let channels = if stereo { 2 } else { 1 };
    let low_water = low_water_samples(t.pull_frames, t.rate, channels);
    let prime = prime_frames(low_water, t.rate, channels);
    drain_streams(peers, &mut StreamDrain {
        now: t.now,
        ring_paced: t.ring_paced,
        low_water,
        prime,
        stereo,
        volume: t.volume,
        any_remote_speaking: t.any_remote_speaking,
        ducker,
        prod: ring.prod,
        out,
    });
}

/// Smooth stream-audio ducking envelope: lowers watched stream volume while
/// remote voice peers are speaking, holds briefly, then swells smoothly back up.
pub(crate) struct StreamDucker {
    enabled: bool,
    /// Damping percentage 0..=100 (0 = no attenuation, 100 = full mute while ducked).
    amount: u8,
    /// Current multiplier (0.0..=1.0).
    gain: f32,
    /// Remaining 20 ms hold frames before starting release.
    hold_remaining: u32,
}

impl StreamDucker {
    /// Hold ducked for 500 ms (25 × 20 ms) after the last speaker stops.
    const HOLD_FRAMES: u32 = 25;
    /// Full-range drop in ~60 ms (3 frames).
    const ATTACK_STEP: f32 = 1.0 / 3.0;
    /// Full-range recovery in ~320 ms (16 frames).
    const RELEASE_STEP: f32 = 1.0 / 16.0;

    pub fn new() -> Self {
        Self { enabled: false, amount: 50, gain: 1.0, hold_remaining: 0 }
    }

    pub fn set(&mut self, enabled: bool, amount: u8) {
        self.enabled = enabled;
        self.amount = amount.min(100);
        if !enabled {
            self.hold_remaining = 0;
        }
    }

    /// Perceptual loudness reduction floor for `amount` (0..=100):
    /// 50% ducking = -10 dB (half as loud), 75% = -20 dB (1/4 as loud), 100% = mute.
    #[inline]
    pub(crate) fn perceptual_floor(amount: u8) -> f32 {
        let rem = 1.0 - (amount.min(100) as f32 / 100.0);
        if rem <= 0.0 {
            0.0
        } else {
            // 10^(10 * log2(rem) / 20) = rem^(1 / (2 * log10(2)))
            rem.powf(1.0 / (2.0 * 2.0f32.log10()))
        }
    }

    /// Advance one 20 ms stream frame. Returns `(from_gain, to_gain)` to ramp
    /// smoothly across the frame's samples.
    pub fn step(&mut self, speaking: bool) -> (f32, f32) {
        let prev = self.gain;
        let floor = Self::perceptual_floor(self.amount);
        let target = if !self.enabled || self.amount == 0 {
            self.hold_remaining = 0;
            1.0
        } else if speaking {
            self.hold_remaining = Self::HOLD_FRAMES;
            floor
        } else if self.hold_remaining > 0 {
            self.hold_remaining -= 1;
            floor
        } else {
            1.0
        };
        if target < self.gain {
            self.gain = (self.gain - Self::ATTACK_STEP).max(target);
        } else if target > self.gain {
            self.gain = (self.gain + Self::RELEASE_STEP).min(target);
        }
        (prev, self.gain)
    }
}

/// What `drain_streams` needs from the pipeline (section 4b).
pub(crate) struct StreamDrain<'a> {
    pub now: Instant,
    /// Make a slot when the stream ring is below `low_water`; else on the
    /// 20 ms clock (`StreamOut::drain_time`).
    pub ring_paced: bool,
    pub low_water: usize,
    pub prime: usize,
    pub stereo: bool,
    /// Linear viewer stream gain (`>= 0.0`; `1.0` = 0 dB, `6.201` = 300% loudness).
    pub volume: f32,
    /// Whether any audible remote peer is currently speaking (drives stream ducking).
    pub any_remote_speaking: bool,
    pub ducker: &'a mut StreamDucker,
    pub prod: &'a std::sync::Mutex<ringbuf::HeapProd<f32>>,
    pub out: &'a mut StreamOut,
}

/// How far the clock-paced stream mix may fall behind (as voice's drain).
const STREAM_MAX_BEHIND: Duration = Duration::from_millis(100);

/// Mix every watched stream's due audio into the stream ring (section 4b).
///
/// The ring holds one stream of audio, so the streams are mixed into it 20 ms
/// at a time: a *slot* takes the next frame of every stream that has one, sums
/// them, and pushes the sum once. Before this every peer pushed its own frames
/// into the shared ring in turn: with two watched streams that have sound,
/// the first filled the ring and the second was never heard (or, with no
/// device, the two were played one after the other), and the ducker was
/// stepped once per frame of each stream (audit 2, D-15). Now the ducker
/// steps once per slot, which is 20 ms of the mix whatever the number of
/// streams, and its ramp runs across the mix, so every stream's gain is
/// continuous from one of its frames to the next.
///
/// With one stream a slot is that stream's frame, and what reaches the ring is
/// exactly what the per-peer drain pushed (`stream_mix_tests`, against a
/// frozen copy of it): the same frames, decoded, faded, dropped and ducked the
/// same way, at the same moments.
pub(crate) fn drain_streams(peers: &mut HashMap<PeerKey, PeerAudio>, cx: &mut StreamDrain<'_>) {
    let frame_dur = Duration::from_millis(20);
    let now = cx.now;
    let mut any = false;
    for peer in peers.values_mut() {
        if peer.stream_audio_decoder.is_some() {
            peer.stream_jitter.set_prime_frames(if cx.ring_paced { cx.prime } else { 0 });
            peer.stream_tick_drained = 0;
            any = true;
        }
    }
    if !any {
        return;
    }
    if !cx.ring_paced && now.duration_since(cx.out.drain_time) > STREAM_MAX_BEHIND {
        cx.out.drain_time = now - STREAM_MAX_BEHIND;
    }
    let mut mix = [0i32; STEREO_FRAME_SAMPLES];
    let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
    loop {
        let due = if cx.ring_paced {
            let len = cx.prod.lock().map(|p| p.occupied_len()).unwrap_or(usize::MAX);
            len < cx.low_water
        } else {
            now.duration_since(cx.out.drain_time) >= frame_dur
        };
        // A stream may decode MAX_FRAMES_PER_TICK frames per tick (kept and
        // dropped ones alike), as when each stream drained on its own.
        let budget = peers
            .values()
            .any(|p| p.stream_audio_decoder.is_some() && p.stream_tick_drained < MAX_FRAMES_PER_TICK);
        if !due || !budget {
            break;
        }
        if !cx.ring_paced {
            cx.out.drain_time += frame_dur;
        }
        let mut slot = Slot { ring_empty: None, restart: cx.out.restart };
        let mut contributors = 0usize;
        for peer in peers.values_mut() {
            if !pull_stream_frame(peer, &mut slot, cx.prod, &mut pcm) {
                continue;
            }
            // Click-free suppression while viewer is rewound on this streamer:
            // drains the jitter buffer normally (zero backlog on return to Live)
            // and ramps gain linearly across one 20 ms frame (960 stereo frames).
            let target_gain = if super::is_stream_audio_suppressed(&peer.name) { 0.0f32 } else { 1.0f32 };
            let start_gain = peer.stream_suppress_gain;
            if start_gain == 0.0 && target_gain == 0.0 {
                continue;
            }
            if start_gain != target_gain {
                let frames = pcm.len() / 2;
                let inv = if frames > 0 { 1.0 / frames as f32 } else { 1.0 };
                let delta = target_gain - start_gain;
                for f in 0..frames {
                    let g = start_gain + delta * (f as f32 * inv);
                    let idx = f * 2;
                    pcm[idx] = (pcm[idx] as f32 * g).round() as i16;
                    pcm[idx + 1] = (pcm[idx + 1] as f32 * g).round() as i16;
                }
                peer.stream_suppress_gain = target_gain;
            }
            if contributors == 0 {
                for (m, &s) in mix.iter_mut().zip(pcm.iter()) {
                    *m = s as i32;
                }
            } else {
                for (m, &s) in mix.iter_mut().zip(pcm.iter()) {
                    *m += s as i32;
                }
            }
            contributors += 1;
        }
        if contributors == 0 {
            // Every stream is idle: what comes next starts from silence.
            if !cx.ring_paced {
                cx.out.drain_time = now;
            }
            break;
        }
        // A stream that had nothing for this slot has a hole in its sound:
        // its next frame starts again from silence, as a stream's first does.
        for peer in peers.values_mut() {
            if peer.stream_audio_decoder.is_some() && !peer.stream_in_slot {
                peer.stream_onset_pending = true;
                peer.stream_gap = true;
            }
        }
        cx.out.restart = false;
        let (duck_from, duck_to) = cx.ducker.step(cx.any_remote_speaking);
        let vol_from = cx.out.played_volume.unwrap_or(cx.volume);
        cx.out.played_volume = Some(cx.volume);
        let fade_out = cx.out.fade_next;
        push_stream_mix(&mix, (vol_from * duck_from, cx.volume * duck_to), fade_out, cx.stereo, cx.prod, cx.out);
        if fade_out {
            // The last slot in the old layout: it plays whole, then the
            // layout changes (`StreamOut::layout_step`).
            cx.out.flush(cx.stereo, cx.prod);
            cx.out.fade_next = false;
            cx.out.faded = true;
            break;
        }
    }
}

/// One slot of the stream mix, as `pull_stream_frame` sees it.
struct Slot {
    /// Whether the stream ring was empty, read once per slot by the first
    /// stream that asks (at the moment the per-peer drain read it).
    ring_empty: Option<bool>,
    /// The ring was emptied under us (`StreamOut::restart`): every frame of
    /// this slot fades in.
    restart: bool,
}

/// The next playable frame of `peer`'s stream audio, into `pcm` (20 ms of
/// 48 kHz stereo): decoded (or concealed), with its own concealment fade,
/// catch-up drops, onset fade-in and splice crossfade. False when it has none
/// for this slot: idle (nothing buffered) or out of this tick's budget.
fn pull_stream_frame(
    peer: &mut PeerAudio,
    slot: &mut Slot,
    prod: &std::sync::Mutex<ringbuf::HeapProd<f32>>,
    pcm: &mut [i16; STEREO_FRAME_SAMPLES],
) -> bool {
    peer.stream_in_slot = false;
    let Some(decoder) = peer.stream_audio_decoder.as_mut() else {
        return false;
    };
    loop {
        if peer.stream_tick_drained >= MAX_FRAMES_PER_TICK {
            return false;
        }
        let frame = peer.stream_jitter.drain();
        if frame == Frame::Idle {
            // Nothing to play: what comes next starts from silence. Done for
            // this tick.
            peer.stream_onset_pending = true;
            peer.stream_concealed_level = 1.0;
            peer.stream_tick_drained = MAX_FRAMES_PER_TICK;
            return false;
        }
        peer.stream_tick_drained += 1;
        *pcm = [0i16; STEREO_FRAME_SAMPLES];
        let decode_ok = match &frame {
            Frame::Packet(data) => decoder.decode(data, pcm).is_ok(),
            Frame::Lost => {
                // Packet lost with later frames buffered — try in-band FEC from
                // the next packet, else fall back to plain PLC.
                if let Some(next_data) = peer.stream_jitter.peek_next() {
                    decoder.decode_fec(next_data, pcm).is_ok()
                } else {
                    decoder.decode(&[], pcm).is_ok()
                }
            }
            Frame::Expand => decoder.decode(&[], pcm).is_ok(), // PLC
            Frame::Idle => unreachable!(),
        };
        let was_expand = frame == Frame::Expand;
        if let Frame::Packet(data) = frame {
            peer.stream_jitter.recycle(data);
        }
        if !decode_ok {
            continue;
        }
        // The stream's packets stopped (a stall, or the stream ended
        // without a word): the concealment fades to silence across the
        // episode, as voice's does, instead of repeating at level until
        // it is cut off.
        if was_expand {
            let level = |k: f32| (1.0 - k / (super::jitter::MAX_EXPAND_FRAMES as f32 + 1.0)).powi(2);
            let k = peer.stream_jitter.expand_index() as f32;
            let (from, to) = (level(k - 1.0), level(k));
            let n = STEREO_FRAME_SIZE as f32;
            for (i, lr) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = from + (to - from) * ((i + 1) as f32 / n);
                lr[0] = (lr[0] as f32 * g) as i16;
                lr[1] = (lr[1] as f32 * g) as i16;
            }
            peer.stream_concealed_level = to;
        } else if peer.stream_concealed_level < 1.0 {
            // Resumed: back up from the concealment's level (see voice).
            let from = peer.stream_concealed_level;
            peer.stream_concealed_level = 1.0;
            let n = STEREO_FRAME_SIZE as f32;
            for (i, lr) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = from + (1.0 - from) * ((i + 1) as f32 / n);
                lr[0] = (lr[0] as f32 * g) as i16;
                lr[1] = (lr[1] as f32 * g) as i16;
            }
        }
        let quiet = {
            let sum_sq: f64 = pcm.iter().map(|&s| (s as f64) * (s as f64)).sum();
            let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
            rms < 32768.0 * 0.0056 // ≈ -45 dBFS
        };
        if peer.stream_jitter.should_drop_excess(quiet) {
            // Cut to catch up. Kept (the first of a run: it is what the
            // last played frame runs into) so the next played frame can
            // start as a crossfade out of it; butting that frame against
            // the last played one is a step in the wave.
            if !peer.stream_cut_held {
                peer.stream_cut = *pcm;
                peer.stream_cut_held = true;
            }
            continue;
        }
        let ring_empty = *slot
            .ring_empty
            .get_or_insert_with(|| prod.lock().map(|p| p.occupied_len() == 0).unwrap_or(false));
        if (peer.stream_onset_pending && (ring_empty || peer.stream_gap)) || slot.restart {
            // Playback starts (the stream's first audio, after a pause or a
            // hole in the mix, on a new device): the whole first frame fades
            // in, as a talkspurt's does. A stream's audio starts wherever its
            // wave happens to be.
            let n = STEREO_FRAME_SIZE as f32;
            for (i, lr) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = i as f32 / n;
                lr[0] = (lr[0] as f32 * g) as i16;
                lr[1] = (lr[1] as f32 * g) as i16;
            }
        } else if peer.stream_cut_held {
            crossfade_in(&peer.stream_cut, pcm, 2);
        }
        peer.stream_cut_held = false;
        peer.stream_onset_pending = false;
        peer.stream_gap = false;
        peer.stream_in_slot = true;
        return true;
    }
}

/// Push one slot of the mix (the streams' frames summed, interleaved 48 kHz
/// stereo) into the f32 stream ring, ramping gain from `gain.0` to `gain.1`
/// across the slot, through `out.limiter` (zero-latency stereo-linked peak
/// limiter), and resampled to the device's rate if needed.
fn push_stream_mix(
    mix: &[i32; STEREO_FRAME_SAMPLES],
    gain: (f32, f32),
    fade_out: bool,
    stereo: bool,
    prod: &std::sync::Mutex<ringbuf::HeapProd<f32>>,
    out: &mut StreamOut,
) {
    let (gain_from, gain_to) = gain;
    let frame_n = STEREO_FRAME_SIZE as f32;
    // `fade_out`: the last slot before the ring changes layout, faded to
    // silence across it (as `fade_out_frame` does a voice frame).
    let sample_gain = |i: usize| -> f32 {
        let g = if (gain_from - gain_to).abs() <= 1e-6 {
            gain_to
        } else {
            gain_from + (gain_to - gain_from) * ((i + 1) as f32 / frame_n)
        };
        if fade_out { g * (1.0 - (i + 1) as f32 / frame_n) } else { g }
    };
    if out.resampler.is_none() {
        // Output device is 48kHz — peak-limit and push f32 directly
        if let Ok(mut prod) = prod.lock() {
            for i in 0..STEREO_FRAME_SIZE {
                let g = sample_gain(i);
                let l = mix[i * 2] as f32 / 32768.0 * g;
                let r = mix[i * 2 + 1] as f32 / 32768.0 * g;
                if stereo {
                    let (ll, lr) = out.limiter.process_stereo(l, r);
                    if prod.vacant_len() >= 2 {
                        prod.push_slice(&[ll, lr]);
                    }
                } else {
                    let mono = out.limiter.process_mono((l + r) * 0.5);
                    let _ = prod.try_push(mono);
                }
            }
        }
    } else if let Some(ref mut resampler) = out.resampler {
        // Peak-limit stereo at 48kHz, resample → output device rate, then push f32
        for i in 0..STEREO_FRAME_SIZE {
            let g = sample_gain(i);
            let l = mix[i * 2] as f32 / 32768.0 * g;
            let r = mix[i * 2 + 1] as f32 / 32768.0 * g;
            let (ll, lr) = out.limiter.process_stereo(l, r);
            out.accum_l.push(ll as f64);
            out.accum_r.push(lr as f64);
        }
        let mut needed = resampler.input_frames_next();
        while out.accum_l.len() >= needed && out.accum_r.len() >= needed {
            out.scratch_l.clear();
            out.scratch_l.extend(out.accum_l.drain(..needed));
            out.scratch_r.clear();
            out.scratch_r.extend(out.accum_r.drain(..needed));
            if let Ok((_, frames)) = resampler.process_into_buffer(&[&out.scratch_l, &out.scratch_r], &mut out.resamp_out, None) {
                if let Ok(mut prod) = prod.lock() {
                    push_resampled(&mut prod, &out.resamp_out, frames, stereo);
                }
            }
            needed = resampler.input_frames_next();
        }
    }
}

#[cfg(test)]
#[path = "stream_mix_tests.rs"]
mod stream_mix_tests;

// ── Dedicated voice UDP receive thread ──────────────────────────────────────
//
// Reads voice packets (AUDIO, STREAM_AUDIO, PING) from the voice UDP socket
// and forwards them to the audio processing thread. Video packets arrive on
// a separate media socket handled by the video recv thread in mod.rs.
//
// Every receive error is transient (review A2, udp_recv.rs): an oversized
// datagram on Windows or an ICMP unreachable after a relay restart used to
// end this loop and, with it, incoming voice, while TCP and the UI stayed
// connected. It ends on the stop flag, or when the audio thread has dropped
// its receiver (that thread's own shutdown or crash, which it reports).

/// Stops the receive loop when dropped, including while a panic unwinds:
/// sets its flag and wakes it (its read on Unix, its wait on Windows).
struct StopOnDrop(Arc<AtomicBool>, Arc<Waker>, Arc<MediaSocket>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        self.1.wake();
        #[cfg(unix)]
        self.2.wake_reader();
    }
}

fn voice_recv_thread(
    socket: Arc<MediaSocket>,
    mut audio_tx: ringbuf::HeapProd<u8>,
    event_tx: std::sync::mpsc::Sender<VoiceEvent>,
    drops: Arc<std::sync::atomic::AtomicU64>,
    stop: Arc<AtomicBool>,
    waker: Arc<Waker>,
) {
    // How the loop sleeps until a datagram. Unix: in the read itself, one
    // syscall per datagram like the 1 ms read-timeout loop it replaced, so
    // each packet is handed over at least as promptly (a wait + read pair
    // measured ~10 µs later at the median); the stop shuts the read side
    // down (`MediaSocket::wake_reader`). Linux needs no read timeout; other
    // Unixes keep READ_GUARD as a safety net for the wake. Windows: in
    // `udp_recv::wait` (WSAPoll with the waker; a blocked read there can't be
    // woken without closing the socket), READ_GUARD guarding the read after it.
    #[cfg(target_os = "linux")]
    let read_timeout = None;
    #[cfg(not(target_os = "linux"))]
    let read_timeout = Some(READ_GUARD);
    #[cfg(unix)]
    let _ = &waker;
    if let Err(e) = socket.set_read_timeout(read_timeout) {
        log::error!("[voice-recv] set_read_timeout: {}", e);
        let _ = event_tx.send(VoiceEvent::Error(format!(
            "Voice receive couldn't start ({}) — reconnect to hear others",
            e
        )));
        return;
    }

    // Two bytes in front of the datagram take its length, so a record goes
    // into the ring in one piece (`push_datagram`).
    let mut buf = [0u8; 2 + RECV_BUF_SIZE];
    let mut recv_errors = RecvErrors::new("voice-recv");
    let mut recv_count: u64 = 0;
    let mut recv_log_time = Instant::now();

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // Windows: sleep until a datagram (or the stop's wake); nothing else
        // is timed here. Unix sleeps in the read below.
        #[cfg(not(unix))]
        match udp_recv::wait(&socket, &waker, None) {
            Ok(Ready::Socket) => {}
            Ok(Ready::Woken | Ready::Timeout) => continue,
            Err(e) => {
                recv_errors.handle(&e);
                continue;
            }
        }
        // The relay's bind challenges (review S11) are answered inside
        // MediaSocket, which hands this loop an empty read for them; a
        // sealed socket's skipped datagrams too (it returns to this loop
        // rather than reading past what is queued: `recv_ready`).
        match socket.recv_ready(&mut buf[2..]) {
            // Cut short to fit the buffer: bigger than anything we send.
            Ok(inner) if is_oversized(inner.end) => recv_errors.ok(),
            Ok(inner) if !inner.is_empty() => {
                recv_errors.ok();
                recv_count += 1;
                if recv_log_time.elapsed() >= Duration::from_secs(5) {
                    log::debug!("[voice-recv] 5s stats: packets={}", recv_count);
                    recv_count = 0;
                    recv_log_time = Instant::now();
                }

                // Forward all packets on the voice socket to the audio thread.
                // No type classification needed — only voice packets arrive here.
                if !audio_tx.read_is_held() {
                    break; // the audio thread is gone
                }
                // `inner` is relative to buf[2..]: the record is the two
                // bytes before the datagram, then the datagram.
                let rec = inner.start..inner.end + 2;
                if !push_datagram(&mut audio_tx, &mut buf[rec]) {
                    // Audio thread is behind — drop this packet.
                    // The jitter buffer's PLC will smooth the gap.
                    drops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Ok(_) => recv_errors.ok(),
            Err(e) => recv_errors.handle(&e),
        }
    }

    log::info!("[voice-recv] Exiting");
}

#[cfg(test)]
mod recv_tests {
    use super::*;
    use std::net::UdpSocket;
    use std::sync::mpsc::channel;

    /// The recv thread → audio thread ring, as the pipeline makes it.
    fn ring() -> (ringbuf::HeapProd<u8>, ringbuf::HeapCons<u8>) {
        HeapRb::<u8>::new(VOICE_RX_RING_BYTES).split()
    }

    /// The next datagram the recv thread handed over, waiting up to 2 s.
    fn next_datagram(rx: &mut ringbuf::HeapCons<u8>) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; RECV_BUF_SIZE];
        loop {
            if let Some(n) = pop_datagram(rx, &mut buf) {
                return buf[..n].to_vec();
            }
            assert!(Instant::now() < deadline, "no datagram handed over");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A relay restart, as the voice socket sees it: our datagrams to the
    /// closed port come back as ICMP unreachable, so the connected socket
    /// reads ECONNREFUSED (on Linux). The loop used to end there; it must
    /// keep running and deliver the relay's next datagram.
    #[cfg(target_os = "linux")]
    #[test]
    fn voice_recv_survives_connection_refused() {
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(relay_addr).unwrap();
        let client_addr = client.local_addr().unwrap();
        drop(relay); // the relay goes away

        let socket = Arc::new(MediaSocket::plain(client, "7"));
        let (audio_tx, mut audio_rx) = ring();
        let (event_tx, event_rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(Waker::new().unwrap());
        let handle = {
            let (socket, stop, waker) = (socket.clone(), stop.clone(), waker.clone());
            std::thread::spawn(move || {
                voice_recv_thread(socket, audio_tx, event_tx, Arc::new(Default::default()), stop, waker)
            })
        };

        // Our keepalives to the dead port: each ICMP reply is one refused
        // receive (or a refused send, whichever syscall comes first).
        for _ in 0..20 {
            let _ = socket.send(b"keepalive");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!handle.is_finished(), "voice receive ended on ECONNREFUSED");

        // The relay is back on the same port and sends audio.
        let relay = UdpSocket::bind(relay_addr).unwrap();
        relay.send_to(b"\x00audio from the relay", client_addr).unwrap();
        let got = next_datagram(&mut audio_rx);
        assert_eq!(got, b"\x00audio from the relay");

        // An oversized datagram (cut to the buffer) is dropped; the loop
        // goes on to the next one.
        relay.send_to(&[0u8; RECV_BUF_SIZE + 100], client_addr).unwrap();
        relay.send_to(b"\x00next", client_addr).unwrap();
        let got = next_datagram(&mut audio_rx);
        assert_eq!(got, b"\x00next");

        drop(StopOnDrop(stop, waker, socket.clone()));
        handle.join().unwrap();
        assert!(event_rx.try_recv().is_err(), "no error event for transient errors");
    }

    #[test]
    fn voice_recv_stops_on_flag_and_when_the_audio_thread_is_gone() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(peer.local_addr().unwrap()).unwrap();
        let socket = Arc::new(MediaSocket::plain(client, "7"));

        // The stop flag and its wake, on a silent socket: the loop sleeps in
        // its read (no read timeout polls the socket) and ends at once.
        let (audio_tx, _audio_rx) = ring();
        let (event_tx, _event_rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(Waker::new().unwrap());
        let handle = {
            let (socket, stop, waker) = (socket.clone(), stop.clone(), waker.clone());
            std::thread::spawn(move || {
                voice_recv_thread(socket, audio_tx, event_tx, Arc::new(Default::default()), stop, waker)
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        let guard = StopOnDrop(stop, waker, socket.clone());
        let t0 = Instant::now();
        drop(guard); // what an unwinding audio pipeline does
        handle.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250), "stop took {:?}", t0.elapsed());

        // The audio thread's receiver dropped: the next datagram ends it.
        // (A fresh socket: the stop above shut that one's read side.)
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(peer.local_addr().unwrap()).unwrap();
        let client_addr = client.local_addr().unwrap();
        let socket = Arc::new(MediaSocket::plain(client, "7"));
        let (audio_tx, audio_rx) = ring();
        let (event_tx, _event_rx) = channel();
        drop(audio_rx);
        let handle = {
            let socket = socket.clone();
            std::thread::spawn(move || {
                voice_recv_thread(
                    socket,
                    audio_tx,
                    event_tx,
                    Arc::new(Default::default()),
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(Waker::new().unwrap()),
                )
            })
        };
        peer.send_to(b"\x00audio", client_addr).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(handle.is_finished());
    }

    /// A sealed (P2P) socket: a datagram the loop doesn't surface (a peer's
    /// PING, reflected inside MediaSocket) hands the loop back to its stop
    /// check before it sleeps again, and a stop ends it at once (the read
    /// side shut down, plus a loopback byte for an unconnected socket). The
    /// next real datagram still arrives.
    #[test]
    fn sealed_loop_stops_at_once_after_a_reflected_ping() {
        use crate::media::media_socket::SocketKeys;
        use crate::media::packet::UdpAudioPacket;
        let ka = SocketKeys { tx_key: [1; 32], rx_key: [2; 32], tx_salt: [1; 4], rx_salt: [2; 4] };
        let kb = SocketKeys { tx_key: [2; 32], rx_key: [1; 32], tx_salt: [2; 4], rx_salt: [1; 4] };
        let a = MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), ka, "1");
        let b = Arc::new(MediaSocket::sealed(UdpSocket::bind("127.0.0.1:0").unwrap(), kb, "2"));
        a.set_peer(b.local_addr().unwrap());
        b.set_peer(a.local_addr().unwrap());

        let (audio_tx, mut audio_rx) = ring();
        let (event_tx, _event_rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(Waker::new().unwrap());
        let handle = {
            let (b, stop, waker) = (b.clone(), stop.clone(), waker.clone());
            std::thread::spawn(move || {
                voice_recv_thread(b, audio_tx, event_tx, Arc::new(Default::default()), stop, waker)
            })
        };
        a.send(&UdpAudioPacket::new_ping("1", 5).to_bytes()).unwrap();
        let audio = UdpAudioPacket::new_audio("1", 1, b"after the ping").unwrap().to_bytes();
        std::thread::sleep(Duration::from_millis(30));
        a.send(&audio).unwrap();
        assert_eq!(next_datagram(&mut audio_rx), audio);
        // The ping came back to a, reflected.
        a.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut buf = [0u8; RECV_BUF_SIZE];
        assert!(a.recv(&mut buf).unwrap() > 0);

        a.send(&UdpAudioPacket::new_ping("1", 6).to_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let t0 = Instant::now();
        drop(StopOnDrop(stop, waker, b.clone()));
        handle.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(200), "stop took {:?}", t0.elapsed());
    }

    /// The loop this one replaced: `recv` with a 1 ms read timeout, the
    /// datagram copied into a Vec for the audio thread.
    fn old_voice_recv_loop(socket: Arc<MediaSocket>, audio_tx: std::sync::mpsc::SyncSender<Vec<u8>>, stop: Arc<AtomicBool>) {
        socket.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        let mut buf = [0u8; RECV_BUF_SIZE];
        while !stop.load(Ordering::Relaxed) {
            if let Ok(n) = socket.recv(&mut buf) {
                if n >= 1 {
                    let _ = audio_tx.try_send(buf[..n].to_vec());
                }
            }
        }
    }

    /// Hand-off latency, datagram sent → visible to the audio thread, of this
    /// loop (blocking read, records into the byte ring) against the loop it
    /// replaced (1 ms read timeout, a Vec per datagram into a channel): no
    /// worse, so the jitter buffer sees every packet at least as early as
    /// before. Both loops run at once on their own socket pairs and take
    /// turns (so CPU frequency and load hit both alike): 2 × 300 datagrams
    /// 0.2–4 ms apart (inside and across the old loop's 1 ms slices); the
    /// consumer spins on each queue (`try_recv` / the ring) as the audio
    /// thread's tick would find it, and stamps each arrival.
    #[test]
    fn handoff_is_as_prompt_as_the_1ms_poll() {
        let pair = || {
            let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            client.connect(peer.local_addr().unwrap()).unwrap();
            peer.connect(client.local_addr().unwrap()).unwrap();
            (peer, Arc::new(MediaSocket::plain(client, "7")))
        };
        let (old_peer, old_sock) = pair();
        let (new_peer, new_sock) = pair();
        let (ring_tx, mut ring_rx) = ring();
        let (vec_tx, vec_rx) = std::sync::mpsc::sync_channel(64);
        let (event_tx, _event_rx) = channel();
        let old_stop = Arc::new(AtomicBool::new(false));
        let new_stop = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(Waker::new().unwrap());
        let old_handle = {
            let (s, stop) = (old_sock.clone(), old_stop.clone());
            std::thread::spawn(move || old_voice_recv_loop(s, vec_tx, stop))
        };
        let new_handle = {
            let (s, stop, waker) = (new_sock.clone(), new_stop.clone(), waker.clone());
            std::thread::spawn(move || voice_recv_thread(s, ring_tx, event_tx, Arc::new(Default::default()), stop, waker))
        };
        let mut lcg = 0x2545_f491_4f6c_dd1du64;
        let (mut old, mut new) = (Vec::new(), Vec::new());
        let mut buf = [0u8; RECV_BUF_SIZE];
        for i in 0..600 {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            std::thread::sleep(Duration::from_micros(200 + (lcg >> 33) % 3800));
            let use_new = i % 2 == 1;
            let sent = Instant::now();
            if use_new { new_peer.send(b"\x00voice").unwrap(); } else { old_peer.send(b"\x00voice").unwrap(); }
            loop {
                let got = if use_new { pop_datagram(&mut ring_rx, &mut buf).is_some() } else { vec_rx.try_recv().is_ok() };
                if got {
                    break;
                }
                assert!(sent.elapsed() < Duration::from_secs(2), "never handed over");
                std::hint::spin_loop();
            }
            if use_new { new.push(sent.elapsed()) } else { old.push(sent.elapsed()) }
        }
        old_stop.store(true, Ordering::Relaxed);
        old_handle.join().unwrap();
        drop(StopOnDrop(new_stop, waker, new_sock));
        new_handle.join().unwrap();
        old.sort();
        new.sort();
        let pct = |v: &[Duration], p: usize| v[(v.len() * p / 100).min(v.len() - 1)];
        println!(
            "hand-off µs p10 / p50 / p90 / p99: 1 ms poll {} / {} / {} / {}; blocking read {} / {} / {} / {}",
            pct(&old, 10).as_micros(), pct(&old, 50).as_micros(), pct(&old, 90).as_micros(), pct(&old, 99).as_micros(),
            pct(&new, 10).as_micros(), pct(&new, 50).as_micros(), pct(&new, 90).as_micros(), pct(&new, 99).as_micros(),
        );
        // Both are one kernel wakeup and one read; allow scheduler noise from
        // tests running alongside, never a systematic delay.
        assert!(pct(&new, 50) <= pct(&old, 50) + pct(&old, 50) / 2 + Duration::from_micros(20));
        assert!(pct(&new, 90) <= pct(&old, 90) * 2 + Duration::from_micros(100));
    }
}

#[cfg(test)]
mod rx_tests {
    //! The voice receive path (sections 4 and 4b) driven without devices or
    //! sockets: datagrams through the recv thread's byte ring into
    //! `on_voice_datagram`, then `drain_peer_voice` into each peer's ring, a
    //! simulated device pulling 20 ms per peer per step.
    use super::*;
    use crate::media::frame_crypto::{AudioSealer, EpochKeys, KeyRing, SharedKeyRing};
    use crate::media::packet::UdpAudioPacket;
    use crate::media::peer::PeerCons;
    use crate::test_alloc::allocations_on_this_thread;
    use ringbuf::traits::Consumer;

    const PEERS: [&str; 3] = ["101", "102", "103"];
    const ME: &str = "9";
    const STEPS: usize = 400;
    const WARM_UP: usize = 120;

    fn rings() -> (Vec<KeyRing>, SharedKeyRing) {
        let members: Vec<String> = PEERS.iter().chain([&ME]).map(|s| s.to_string()).collect();
        let keys = EpochKeys::derive(1, &[7u8; 32], &members);
        let senders = PEERS.iter().map(|p| KeyRing::empty(p).rotated(keys.clone())).collect();
        (senders, Arc::new(ArcSwap::from_pointee(KeyRing::empty(ME).rotated(keys))))
    }

    /// (step, datagram) for each peer's 20 ms frames: a tone per peer, sealed
    /// or plain. `rough`: every 29th packet lost, pairs swapped every 17, and
    /// steps 200–206 held back and delivered at once on step 207.
    fn datagrams(sealed: bool, rough: bool) -> Vec<(usize, Vec<u8>)> {
        let (senders, _) = rings();
        let mut out = Vec::new();
        for (pi, peer) in PEERS.iter().enumerate() {
            let mut enc = super::super::codec::OpusEncoder::new(64_000).unwrap();
            let sealer = AudioSealer::new(Kind::Voice);
            let mut opus = [0u8; MAX_OPUS_FRAME_SIZE];
            for step in 0..STEPS {
                let mut frame = [0i16; FRAME_SIZE];
                for (i, s) in frame.iter_mut().enumerate() {
                    let t = (step * FRAME_SIZE + i) as f64 / 48_000.0;
                    *s = ((2.0 * std::f64::consts::PI * (180.0 + 70.0 * pi as f64) * t).sin() * 7_000.0) as i16;
                }
                let n = enc.encode(&frame, &mut opus).unwrap();
                let mut flagged = vec![0u8];
                flagged.extend_from_slice(&opus[..n]);
                let seq = step as u16;
                let pkt = if sealed {
                    let s = sealer.seal(&senders[pi], seq, &flagged).unwrap();
                    UdpAudioPacket::new_typed(crate::media::frame_crypto::PACKET_TYPE_AUDIO_SEALED, peer, seq, &s)
                } else {
                    UdpAudioPacket::new_audio(peer, seq, &flagged)
                };
                let mut at = step;
                if rough {
                    if step % 29 == 28 {
                        continue;
                    }
                    if (200..207).contains(&step) {
                        at = 207;
                    }
                }
                out.push((at, pkt.unwrap().to_bytes()));
            }
        }
        if rough {
            for i in (0..out.len() - 1).step_by(17) {
                if out[i].0 == out[i + 1].0 {
                    out.swap(i, i + 1);
                }
            }
        }
        out.sort_by_key(|(at, _)| *at);
        out
    }

    use crate::media::frame_crypto::Kind;

    struct Out {
        /// Each peer's ring as the device pulled it.
        pcm: Vec<Vec<f32>>,
        steady_allocations: u64,
    }

    /// Run the receive path. `old_path`: decode the datagrams as the loop did
    /// before (`UdpAudioPacket::from_bytes`, an allocating open, a Vec per
    /// packet into the jitter buffer); else the new path.
    fn run(sealed: bool, rough: bool, output_rate: u32, old_path: bool) -> Out {
        let dgrams = datagrams(sealed, rough);
        let (_, ring) = rings();
        let ring = sealed.then_some(ring);
        let (event_tx, _event_rx) = std::sync::mpsc::channel();
        let self_key = peer_key(ME);
        let user_volumes = HashMap::new();
        let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::with_capacity(8);
        let (mut prod, mut cons) = HeapRb::<u8>::new(VOICE_RX_RING_BYTES).split();
        let mut rec = [0u8; 2 + RECV_BUF_SIZE];
        let mut dgram = [0u8; RECV_BUF_SIZE];
        let pull = (output_rate / 50) as usize;
        let low_water = pull + (output_rate / 100) as usize;
        let frame_out = FRAME_SIZE * output_rate as usize / 48_000;
        let prime = low_water.div_ceil(frame_out) + 1;
        let mut handles: Vec<(PeerKey, PeerCons)> = Vec::new();
        let mut pcm: Vec<Vec<f32>> = PEERS.iter().map(|_| Vec::with_capacity((STEPS + 20) * pull)).collect();
        let mut pulled = [0.0f32; 2048];
        let t0 = Instant::now();
        let mut next = 0;
        let mut warm = 0;
        // The window is the talking: from WARM_UP to the last packet's step
        // (the 20 steps after it are the talkspurt's end: speaking-stopped
        // events, which allocate in the channel, once per talkspurt).
        let mut talking_end = 0;
        for step in 0..STEPS + 20 {
            if step == WARM_UP {
                warm = allocations_on_this_thread();
            }
            if step == STEPS {
                talking_end = allocations_on_this_thread();
            }
            let now = t0 + Duration::from_millis(step as u64 * 20);
            // The recv thread's side: each datagram into the ring as a record.
            while next < dgrams.len() && dgrams[next].0 <= step {
                let d = &dgrams[next].1;
                rec[2..2 + d.len()].copy_from_slice(d);
                assert!(push_datagram(&mut prod, &mut rec[..2 + d.len()]));
                next += 1;
            }
            // The audio thread's: section 4, then 4b per peer.
            let rx = VoiceRx { ring: ring.as_ref(), self_key: &self_key, output_rate, event_tx: &event_tx };
            while let Some(n) = pop_datagram(&mut cons, &mut dgram) {
                if old_path {
                    let pkt = UdpAudioPacket::from_bytes(&dgram[..n]).unwrap();
                    let name = pkt.sender_id_str();
                    let opened = match &ring {
                        Some(r) => crate::media::frame_crypto::open_audio(&r.load(), Kind::Voice, &name, pkt.sequence, pkt.payload_data()).unwrap(),
                        None => pkt.payload_data().to_vec(),
                    };
                    let peer = peers.entry(peer_key(&name)).or_insert_with(|| PeerAudio::new(name.clone(), output_rate, now));
                    peer.last_packet_time = now;
                    // Stored with its flags byte, as the receive path keeps it (the
                    // drain decodes each packet in its own format: audit 2, C-21).
                    peer.voice_jitter.push_at(pkt.sequence, opened.to_vec(), now, false);
                } else {
                    on_voice_datagram_at(&mut dgram[..n], &rx, &mut peers, now);
                }
            }
            if handles.len() < peers.len() {
                handles = peers.iter().map(|(k, p)| (*k, p.output_handle().cons)).collect();
                handles.sort_by_key(|(k, _)| *k);
            }
            for peer in peers.values_mut() {
                drain_peer_voice(peer, &mut VoiceDrain {
                    now,
                    ring_paced: true,
                    low_water,
                    prime,
                    deafened: false,
                    output_volume: 1.0,
                    user_volumes: &user_volumes,
                    spatial_enabled: false,
                    spatial_ignore_studio: false,
                    spatial_positions: None,
                    event_tx: &event_tx,
                    dump: None,
                });
            }
            // The device: one 20 ms pull per peer.
            for (i, (_, c)) in handles.iter().enumerate() {
                let mut c = c.lock().unwrap();
                let got = c.pop_slice(&mut pulled[..pull]);
                pcm[i].extend_from_slice(&pulled[..got]);
                pcm[i].extend(std::iter::repeat(0.0f32).take(pull - got));
            }
        }
        let steady_allocations = talking_end - warm;
        Out { pcm, steady_allocations }
    }

    /// A talking peer costs no heap allocation per packet once warm: three
    /// peers, plain and sealed, at the device's rate and through the
    /// playback resampler.
    #[test]
    fn three_talking_peers_allocate_nothing_in_steady_state() {
        for sealed in [false, true] {
            for rate in [48_000, 44_100] {
                let out = run(sealed, false, rate, false);
                assert_eq!(out.steady_allocations, 0, "sealed={sealed} rate={rate}");
                for p in &out.pcm {
                    // Played throughout: digital silence only before the
                    // first frame and after the last, a real level between.
                    let zeros = p.iter().filter(|s| **s == 0.0).count();
                    let peak = p.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                    assert!(zeros < p.len() / 10 && peak > 3000.0 / 32768.0, "sealed={sealed} rate={rate}: {zeros} zeros, peak {peak}");
                }
            }
        }
    }

    /// The same datagrams, with loss, reordering and a late burst, give the
    /// same PCM through the new path (in-place open, borrowed payloads,
    /// recycled buffers) as through the old one (copy, allocating open, a Vec
    /// per packet), sample for sample.
    #[test]
    fn new_receive_path_gives_the_old_pcm() {
        for sealed in [false, true] {
            for rate in [48_000, 44_100] {
                let old = run(sealed, true, rate, true);
                let new = run(sealed, true, rate, false);
                assert_eq!(old.pcm.len(), new.pcm.len());
                for (o, n) in old.pcm.iter().zip(&new.pcm) {
                    assert!(o.iter().any(|s| s.abs() > 1000.0 / 32768.0));
                    assert!(o == n, "sealed={sealed} rate={rate}: PCM differs");
                }
            }
        }
    }

    /// Strict, and our own packets ignored: plaintext audio is dropped in an
    /// encrypted channel, sealed audio on the plain path, a reflected packet of
    /// ours, a truncated or over-long header; stream audio only for a watched
    /// streamer.
    #[test]
    fn what_reaches_a_jitter_buffer() {
        let (senders, ring) = rings();
        let (event_tx, _rx) = std::sync::mpsc::channel();
        let self_key = peer_key(ME);
        let now = Instant::now();
        let plain = UdpAudioPacket::new_audio("101", 1, b"\x00abc").unwrap().to_bytes();
        let s = AudioSealer::new(Kind::Voice).seal(&senders[0], 1, b"\x00abc").unwrap();
        let sealed = UdpAudioPacket::new_typed(crate::media::frame_crypto::PACKET_TYPE_AUDIO_SEALED, "101", 1, &s).unwrap().to_bytes();
        let ours = UdpAudioPacket::new_audio(ME, 1, b"\x00abc").unwrap().to_bytes();
        for (with_ring, dgram, heard) in [
            (true, &plain, false),
            (true, &sealed, true),
            (false, &sealed, false),
            (false, &plain, true),
            (false, &ours, false),
        ] {
            let mut peers = HashMap::new();
            let rx = VoiceRx { ring: with_ring.then_some(&ring), self_key: &self_key, output_rate: 48_000, event_tx: &event_tx };
            let got = on_voice_datagram_at(&mut dgram.clone(), &rx, &mut peers, now);
            assert_eq!(got == Datagram::NewPeer, heard, "ring={with_ring}");
            assert_eq!(peers.len(), heard as usize);
            if heard {
                assert_eq!(peers[&peer_key("101")].voice_jitter.len(), 1);
                assert_eq!(peers[&peer_key("101")].name, "101");
            }
        }
        let mut peers = HashMap::new();
        let rx = VoiceRx { ring: None, self_key: &self_key, output_rate: 48_000, event_tx: &event_tx };
        assert_eq!(on_voice_datagram_at(&mut plain[..plain.len() - 1].to_vec(), &rx, &mut peers, now), Datagram::Other);
        assert_eq!(on_voice_datagram_at(&mut plain[..20].to_vec(), &rx, &mut peers, now), Datagram::Other);
        let stream = UdpAudioPacket::new_stream_audio("4711", 1, b"opus").unwrap().to_bytes();
        assert_eq!(on_voice_datagram_at(&mut stream.clone(), &rx, &mut peers, now), Datagram::Other);
        assert!(peers.is_empty(), "unwatched stream audio is dropped");
        crate::media::watch_stream_add("4711");
        assert_eq!(on_voice_datagram_at(&mut stream.clone(), &rx, &mut peers, now), Datagram::NewPeer);
        assert_eq!(peers[&peer_key("4711")].stream_jitter.len(), 1);
        crate::media::watch_stream_remove("4711");
        // A PING echo: the round trip, and the event.
        let ping = UdpAudioPacket::new_ping(ME, 0).to_bytes();
        assert!(matches!(on_voice_datagram_at(&mut ping.clone(), &rx, &mut peers, now), Datagram::Ping(_)));
    }

    fn on_voice_datagram_at(d: &mut [u8], rx: &VoiceRx<'_>, peers: &mut HashMap<PeerKey, PeerAudio>, now: Instant) -> Datagram {
        on_voice_datagram(d, rx, peers, &move || now)
    }

    /// a6: an engine hears Studio senders as a new profile's setting says
    /// until the client's saved choice arrives.
    #[test]
    fn an_engine_starts_with_the_settings_default_for_studio_senders() {
        assert_eq!(SPATIAL_IGNORE_STUDIO_DEFAULT, crate::config::AppSettings::default().spatial_ignore_studio_mode);
    }

    /// A peer's Studio Mode (FLAG_STEREO) is reported only when it changes,
    /// never per packet, and cleared when the peer is dropped as stale (a6).
    #[test]
    fn a_peers_studio_mode_is_reported_once_per_change() {
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let self_key = peer_key(ME);
        let now = Instant::now();
        let rx = VoiceRx { ring: None, self_key: &self_key, output_rate: 48_000, event_tx: &event_tx };
        let mut peers = HashMap::new();
        let drain_studio = |rx: &std::sync::mpsc::Receiver<VoiceEvent>| -> Vec<(String, bool)> {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if let VoiceEvent::PeerStudioMode(name, active) = ev {
                    out.push((name, active));
                }
            }
            out
        };

        let mut seq: u16 = 0;
        let send = |flags: u8, seq: &mut u16, peers: &mut HashMap<PeerKey, PeerAudio>, at: Instant| {
            let payload = [flags, 0x01, 0x02, 0x03];
            let mut pkt = UdpAudioPacket::new_audio("101", *seq, &payload).unwrap().to_bytes();
            *seq = seq.wrapping_add(1);
            on_voice_datagram_at(&mut pkt, &rx, peers, at);
        };

        for _ in 0..10 {
            send(0, &mut seq, &mut peers, now);
        }
        for _ in 0..10 {
            send(FLAG_STEREO, &mut seq, &mut peers, now);
        }
        for _ in 0..10 {
            send(0, &mut seq, &mut peers, now);
        }
        assert_eq!(
            drain_studio(&event_rx),
            vec![("101".to_string(), true), ("101".to_string(), false)],
            "ten mono, ten stereo, ten mono must emit exactly true then false"
        );

        // `set_wire_stereo` tracks the newest arrival: a single reordered mono
        // packet arriving between stereo packets flips it and the next stereo
        // packet flips it back (each only on change).
        send(FLAG_STEREO, &mut seq, &mut peers, now);
        send(0, &mut seq, &mut peers, now);
        send(FLAG_STEREO, &mut seq, &mut peers, now);
        send(FLAG_STEREO, &mut seq, &mut peers, now);
        assert_eq!(
            drain_studio(&event_rx),
            vec![("101".to_string(), true), ("101".to_string(), false), ("101".to_string(), true)],
        );

        // Dropping a stale Studio peer clears its Studio Mode before removal.
        assert!(!remove_stale_peers(&mut peers, now + Duration::from_secs(4), &event_tx));
        assert!(drain_studio(&event_rx).is_empty());
        assert!(remove_stale_peers(&mut peers, now + Duration::from_secs(6), &event_tx));
        assert!(peers.is_empty());
        assert_eq!(drain_studio(&event_rx), vec![("101".to_string(), false)]);

        // Dropping a stale mono peer emits no PeerStudioMode event.
        send(0, &mut seq, &mut peers, now);
        assert!(remove_stale_peers(&mut peers, now + Duration::from_secs(6), &event_tx));
        assert!(drain_studio(&event_rx).is_empty());
    }

    #[test]
    fn stream_ducker_attacks_holds_and_releases_smoothly() {
        let mut d = StreamDucker::new();
        // Disabled by default: stays at 1.0 even while speaking.
        assert_eq!(d.step(true), (1.0, 1.0));

        // Enabled at 60% damping -> target floor = 0.4.
        d.set(true, 60);
        let (f0, t0) = d.step(true);
        assert_eq!(f0, 1.0);
        assert!(t0 < 1.0 && t0 > 0.4, "smooth first attack step: {t0}");
        let mut last = t0;
        for _ in 0..4 {
            last = d.step(true).1;
        }
        assert!((last - 0.4).abs() < 1e-5, "settles at 0.4: {last}");

        // Holds at 0.4 across the 500 ms hold window after speech stops.
        for _ in 0..StreamDucker::HOLD_FRAMES {
            assert!((d.step(false).1 - 0.4).abs() < 1e-5);
        }
        // Releases smoothly back to 1.0 after hold expires.
        let (rf, rt) = d.step(false);
        assert!((rf - 0.4).abs() < 1e-5 && rt > 0.4 && rt < 1.0);
        for _ in 0..20 {
            last = d.step(false).1;
        }
        assert!((last - 1.0).abs() < 1e-5);

        // 100% damping reaches full mute (0.0); 0% damping stays at 1.0.
        d.set(true, 100);
        for _ in 0..5 {
            last = d.step(true).1;
        }
        assert_eq!(last, 0.0);
        d.set(true, 0);
        for _ in 0..20 {
            last = d.step(true).1;
        }
        assert_eq!(last, 1.0);
    }

    #[test]
    fn estimate_aec_delay_ms_combines_output_capture_and_ring_latency() {
        // Before pulls are observed: DEVICE_BUFFER_MS output + DEVICE_BUFFER_MS capture.
        assert_eq!(estimate_aec_delay_ms(0, 48_000, 0, 48_000, 0), (DEVICE_BUFFER_MS * 2) as i32);
        // 480-frame (10 ms) pulls + 10 ms capture ring = 30 ms.
        assert_eq!(estimate_aec_delay_ms(480, 48_000, 480, 48_000, 480), 30);
        // Clamped cleanly on extreme values.
        assert_eq!(estimate_aec_delay_ms(96_000, 48_000, 96_000, 48_000, 96_000), 250);
    }

    #[test]
    fn adaptive_fec_attacks_fast_on_loss_and_decays_slowly() {
        let mut fec = AdaptiveFec::new();
        assert_eq!(fec.current(), AdaptiveFec::INITIAL_PERC);

        // Clean 0% loss decays smoothly to MIN_PERC (1%, keeping LBRR armed).
        for _ in 0..8 {
            let _ = fec.update(Some(0.0), false);
        }
        assert_eq!(fec.current(), AdaptiveFec::MIN_PERC);

        // Sudden 12% packet loss attacks immediately on the very first window.
        let jumped = fec.update(Some(12.0), false);
        assert!(jumped.is_some_and(|p| p >= 10), "expected fast FEC jump, got {jumped:?}");

        // Severe loss caps at MAX_PERC (20%).
        for _ in 0..5 {
            let _ = fec.update(Some(35.0), false);
        }
        assert_eq!(fec.current(), AdaptiveFec::MAX_PERC);

        // Clean link decays gradually rather than dropping to 1% in one tick.
        let first_decay = fec.update(Some(0.0), false);
        assert!(first_decay.is_none() || first_decay.unwrap() >= 15, "decay should be gradual: {first_decay:?}");
        for _ in 0..20 {
            let _ = fec.update(Some(0.0), false);
        }
        assert_eq!(fec.current(), AdaptiveFec::MIN_PERC);

        // Missed PING triggers FEC bump even with no remote voice traffic.
        let ping_bump = fec.update(None, true);
        assert!(ping_bump.is_some_and(|p| p >= 8), "missed PING should bump FEC, got {ping_bump:?}");

        // Live OpusEncoder accepts dynamic packet_loss_perc updates cleanly.
        let mut enc = OpusEncoder::new(64_000).unwrap();
        enc.set_packet_loss_perc(fec.current());
        let mut out = [0u8; MAX_OPUS_FRAME_SIZE];
        let n = enc.encode(&[0i16; FRAME_SIZE], &mut out).unwrap();
        assert!(n > 0);
    }

    #[test]
    fn whisper_sealed_roundtrip_emits_whisper_events_and_rejects_spoofing() {
        use crate::media::frame_crypto::{
            self, AudioSealer, EpochKeys, Kind, PACKET_TYPE_AUDIO_SEALED,
            PACKET_TYPE_WHISPER_AUDIO_SEALED,
        };

        let sender = "101";
        let receiver = "202";
        let exporter = [0x42u8; 32];
        let members = vec![sender.to_string(), receiver.to_string()];
        let sender_ring = frame_crypto::new_shared(sender);
        sender_ring.store(Arc::new(sender_ring.load().rotated(EpochKeys::derive(1, &exporter, &members))));
        let recv_ring = frame_crypto::new_shared(receiver);
        recv_ring.store(Arc::new(recv_ring.load().rotated(EpochKeys::derive(1, &exporter, &members))));

        let voice_sealer = AudioSealer::new(Kind::Voice);
        let whisper_sealer = AudioSealer::new(Kind::Whisper);

        // Encode a 440 Hz tone so SpeakingDetector crosses AUDIBLE_OPEN_DB.
        let enc = OpusEncoder::new(64_000).unwrap();
        let mut tone = [0i16; FRAME_SIZE];
        for (i, s) in tone.iter_mut().enumerate() {
            *s = (f32::sin(2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0) * 12_000.0) as i16;
        }
        let mut opus_out = [0u8; MAX_OPUS_FRAME_SIZE];
        let opus_len = enc.encode(&tone, &mut opus_out).unwrap();

        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let self_key = peer_key(receiver);
        let mut peers: HashMap<PeerKey, PeerAudio> = HashMap::new();
        let user_volumes = HashMap::new();
        let t0 = Instant::now();
        let mut seq = 1u16;

        let drain_step = |step: u64, peers: &mut HashMap<PeerKey, PeerAudio>| {
            let now = t0 + Duration::from_millis(step * 20);
            for peer in peers.values_mut() {
                drain_peer_voice(
                    peer,
                    &mut VoiceDrain {
                        now,
                        ring_paced: false,
                        low_water: 2,
                        prime: 1,
                        deafened: false,
                        output_volume: 1.0,
                        user_volumes: &user_volumes,
                        spatial_enabled: false,
                        spatial_ignore_studio: true,
                        spatial_positions: None,
                        event_tx: &event_tx,
                        dump: None,
                    },
                );
            }
        };

        // 1. A normal AUDIO_SEALED packet carrying a spoofed FLAG_WHISPER bit must NOT trigger WhisperingChanged.
        let mut spoofed = Vec::with_capacity(1 + opus_len);
        spoofed.push(FLAG_WHISPER);
        spoofed.extend_from_slice(&opus_out[..opus_len]);
        let sealed_voice = voice_sealer.seal(&sender_ring.load(), seq, &spoofed).unwrap();
        // Verify packet_type downgrade/upgrade fails AAD authentication.
        let mut tampered_type = UdpAudioPacket::new_typed(PACKET_TYPE_WHISPER_AUDIO_SEALED, sender, seq, &sealed_voice)
            .unwrap()
            .to_bytes();
        let rx = VoiceRx { ring: Some(&recv_ring), self_key: &self_key, output_rate: 48_000, event_tx: &event_tx };
        on_voice_datagram_at(&mut tampered_type, &rx, &mut peers, t0);
        assert!(peers.is_empty(), "VOICE ciphertext re-tagged as WHISPER must fail AAD");

        for step in 0..4u64 {
            let sealed = voice_sealer.seal(&sender_ring.load(), seq, &spoofed).unwrap();
            let mut raw = UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, sender, seq, &sealed).unwrap().to_bytes();
            on_voice_datagram_at(&mut raw, &rx, &mut peers, t0 + Duration::from_millis(step * 20));
            seq = seq.wrapping_add(1);
            drain_step(step + 1, &mut peers);
        }
        let events: Vec<VoiceEvent> = event_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(e, VoiceEvent::SpeakingChanged(p, true) if p == sender)),
            "normal speaking should light green ring"
        );
        assert!(
            !events.iter().any(|e| matches!(e, VoiceEvent::WhisperingChanged(_, true))),
            "spoofed FLAG_WHISPER on AUDIO_SEALED must never light purple ring"
        );

        // 2. Real WHISPER_AUDIO_SEALED frames switch the peer into whispering (purple ring).
        let mut clean = Vec::with_capacity(1 + opus_len);
        clean.push(0);
        clean.extend_from_slice(&opus_out[..opus_len]);
        for step in 4..8u64 {
            let sealed = whisper_sealer.seal(&sender_ring.load(), seq, &clean).unwrap();
            let mut raw = UdpAudioPacket::new_typed(PACKET_TYPE_WHISPER_AUDIO_SEALED, sender, seq, &sealed).unwrap().to_bytes();
            on_voice_datagram_at(&mut raw, &rx, &mut peers, t0 + Duration::from_millis(step * 20));
            seq = seq.wrapping_add(1);
            drain_step(step + 1, &mut peers);
        }
        let events: Vec<VoiceEvent> = event_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(e, VoiceEvent::WhisperingChanged(p, true) if p == sender)),
            "WHISPER_AUDIO_SEALED must light purple whisper ring"
        );

        // 3. Returning to normal AUDIO_SEALED clears the purple whisper ring while keeping speaking lit.
        for step in 8..12u64 {
            let sealed = voice_sealer.seal(&sender_ring.load(), seq, &clean).unwrap();
            let mut raw = UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, sender, seq, &sealed).unwrap().to_bytes();
            on_voice_datagram_at(&mut raw, &rx, &mut peers, t0 + Duration::from_millis(step * 20));
            seq = seq.wrapping_add(1);
            drain_step(step + 1, &mut peers);
        }
        let events: Vec<VoiceEvent> = event_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(e, VoiceEvent::WhisperingChanged(p, false) if p == sender)),
            "returning to normal audio must clear purple whisper ring"
        );
    }
}
