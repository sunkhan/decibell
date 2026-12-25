use audiopus::coder::{Decoder, Encoder};
use audiopus::packet::Packet;
use audiopus::{Application, Channels, MutSignals, SampleRate};
use std::convert::TryFrom;

pub const SAMPLE_RATE: u32 = 48000;
pub const CHANNELS: u16 = 1;
pub const FRAME_SIZE: usize = 960; // 20ms at 48kHz mono
/// Opus output buffer. libopus treats the buffer length as a hard cap on
/// the *instant* bitrate (it fits the frame rather than failing), so a
/// frame can never exceed the datagram payload cap — the voice packet
/// spends one byte on its flags, hence `- 1`. ≈ 479 kbps at 20 ms; the
/// configured bitrate is clamped far below that (`MAX_BITRATE_BPS`).
pub const MAX_OPUS_FRAME_SIZE: usize = super::packet::MAX_PAYLOAD_SIZE - 1;
/// Highest bitrate any encoder here accepts. The channel-settings slider
/// stops at 256 kbps and the community server clamps to the same 320, so
/// this is defence in depth against a stray value from an older server.
pub const MAX_BITRATE_BPS: i32 = 320_000;

fn clamp_bitrate(bps: i32) -> i32 {
    bps.clamp(8_000, MAX_BITRATE_BPS)
}

// Stereo constants for stream audio
pub const STEREO_CHANNELS: u16 = 2;
pub const STEREO_FRAME_SIZE: usize = 960; // 20ms at 48kHz — samples per channel
pub const STEREO_FRAME_SAMPLES: usize = STEREO_FRAME_SIZE * 2; // total i16 values (interleaved L,R)

pub struct OpusEncoder {
    encoder: Encoder,
}

impl OpusEncoder {
    /// Default voice bitrate when the server doesn't specify one (matches Discord).
    pub const DEFAULT_BITRATE_BPS: i32 = 64000;

    pub fn new(bitrate_bps: i32) -> Result<Self, String> {
        let mut encoder =
            Encoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip)
                .map_err(|e| format!("Failed to create Opus encoder: {}", e))?;
        let _ = encoder.set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)));
        // Complexity 5 — sweet spot for real-time voice: half the CPU of 10,
        // no perceptible quality difference for speech.
        let _ = encoder.set_complexity(5);
        // DTX off (owner, 2026-12-05, a9): whatever passes the transmit gate is
        // coded as it is, so a held note, hum or room tone is never replaced
        // by comfort noise after a second. Explicit rather than relying on
        // libopus's default, matching Studio Mode (`StereoOpusEncoder::new_studio`).
        let _ = encoder.set_dtx(false);
        // In-band FEC so the decoder can recover from packet loss. Start at a
        // light 2% baseline (keeps LBRR armed without wasting bits on clean
        // links); `AdaptiveFec` in pipeline.rs adjusts this live from 1–20%.
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(2);
        Ok(OpusEncoder { encoder })
    }

    pub fn encode(
        &self,
        pcm: &[i16],
        output: &mut [u8; MAX_OPUS_FRAME_SIZE],
    ) -> Result<usize, String> {
        self.encoder
            .encode(pcm, output)
            .map_err(|e| format!("Opus encode error: {}", e))
    }

    pub fn encode_silence(
        &self,
        output: &mut [u8; MAX_OPUS_FRAME_SIZE],
    ) -> Result<usize, String> {
        let silence = [0i16; FRAME_SIZE];
        self.encode(&silence, output)
    }

    /// Live bitrate change (OPUS_SET_BITRATE) — Opus applies it from the
    /// next encoded frame, no encoder restart needed. Used when an admin
    /// edits the channel bitrate while people are connected.
    pub fn set_bitrate(&mut self, bitrate_bps: i32) {
        let _ = self
            .encoder
            .set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)));
    }

    /// Live expected packet-loss percentage (OPUS_SET_PACKET_LOSS_PERC, 0–100).
    /// Controls how much bitrate Opus reserves for in-band LBRR FEC.
    pub fn set_packet_loss_perc(&mut self, perc: u8) {
        let _ = self.encoder.set_packet_loss_perc(perc.min(100));
    }
}

pub struct StereoOpusEncoder {
    encoder: Encoder,
}

impl StereoOpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self, String> {
        let mut encoder =
            Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                .map_err(|e| format!("Failed to create stereo Opus encoder: {}", e))?;
        encoder
            .set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)))
            .map_err(|e| format!("Failed to set bitrate: {}", e))?;
        let _ = encoder.set_complexity(10);
        let _ = encoder.set_dtx(false);
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(2);
        Ok(StereoOpusEncoder { encoder })
    }

    /// Music / Studio Mode stereo voice encoder: full-band `Application::Audio`,
    /// maximum psychoacoustic complexity (10), DTX disabled so quiet acoustic
    /// passages and reverb tails are never dropped, and adaptive in-band FEC.
    pub fn new_studio(bitrate_bps: i32) -> Result<Self, String> {
        let mut encoder =
            Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                .map_err(|e| format!("Failed to create studio stereo Opus encoder: {}", e))?;
        encoder
            .set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)))
            .map_err(|e| format!("Failed to set studio bitrate: {}", e))?;
        let _ = encoder.set_complexity(10);
        let _ = encoder.set_dtx(false);
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(2);
        Ok(StereoOpusEncoder { encoder })
    }

    /// Offline stereo Opus encoder for MP4 clip export: moderate complexity (5)
    /// and no in-band network FEC (`inband_fec(false)`), running ~2–3× faster
    /// without wasting bits on packet-loss recovery inside a file.
    pub fn new_offline(bitrate_bps: i32) -> Result<Self, String> {
        let mut encoder =
            Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                .map_err(|e| format!("Failed to create offline stereo Opus encoder: {}", e))?;
        encoder
            .set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)))
            .map_err(|e| format!("Failed to set offline bitrate: {}", e))?;
        let _ = encoder.set_complexity(5);
        let _ = encoder.set_dtx(false);
        let _ = encoder.set_inband_fec(false);
        Ok(StereoOpusEncoder { encoder })
    }

    pub fn set_bitrate(&mut self, bitrate_bps: i32) {
        let _ = self
            .encoder
            .set_bitrate(audiopus::Bitrate::BitsPerSecond(clamp_bitrate(bitrate_bps)));
    }

    pub fn set_packet_loss_perc(&mut self, perc: u8) {
        let _ = self.encoder.set_packet_loss_perc(perc.min(100));
    }

    pub fn encode(
        &self,
        pcm: &[i16],
        output: &mut [u8; MAX_OPUS_FRAME_SIZE],
    ) -> Result<usize, String> {
        self.encoder
            .encode(pcm, output)
            .map_err(|e| format!("Stereo Opus encode error: {}", e))
    }

    pub fn encode_silence(
        &self,
        output: &mut [u8; MAX_OPUS_FRAME_SIZE],
    ) -> Result<usize, String> {
        let silence = [0i16; STEREO_FRAME_SAMPLES];
        self.encode(&silence, output)
    }
}

pub struct StereoOpusDecoder {
    decoder: Decoder,
}

impl StereoOpusDecoder {
    pub fn new() -> Result<Self, String> {
        let decoder = Decoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| format!("Failed to create stereo Opus decoder: {}", e))?;
        Ok(StereoOpusDecoder { decoder })
    }

    pub fn decode(
        &mut self,
        opus_data: &[u8],
        output: &mut [i16; STEREO_FRAME_SAMPLES],
    ) -> Result<usize, String> {
        let packet = if opus_data.is_empty() {
            None
        } else {
            Some(
                Packet::try_from(opus_data)
                    .map_err(|e| format!("Invalid stereo Opus packet: {}", e))?,
            )
        };

        let mut_signals = MutSignals::try_from(output.as_mut_slice())
            .map_err(|e| format!("MutSignals error: {}", e))?;

        self.decoder
            .decode(packet, mut_signals, false)
            .map_err(|e| format!("Stereo Opus decode error: {}", e))
    }

    /// Decode in-band FEC recovery audio from the *following* stereo packet.
    pub fn decode_fec(
        &mut self,
        next_opus_data: &[u8],
        output: &mut [i16; STEREO_FRAME_SAMPLES],
    ) -> Result<usize, String> {
        if next_opus_data.is_empty() {
            return self.decode(&[], output);
        }
        let packet = Packet::try_from(next_opus_data)
            .map_err(|e| format!("Invalid stereo FEC Opus packet: {}", e))?;
        let mut_signals = MutSignals::try_from(output.as_mut_slice())
            .map_err(|e| format!("MutSignals error: {}", e))?;
        self.decoder
            .decode(Some(packet), mut_signals, true)
            .map_err(|e| format!("Stereo Opus FEC decode error: {}", e))
    }

    /// Back to the state of a new decoder (`OPUS_RESET_STATE`): a stream
    /// from a new encoder starts here. Allocates nothing.
    pub fn reset(&mut self) {
        use audiopus::coder::GenericCtl;
        let _ = self.decoder.reset_state();
    }
}

pub struct OpusDecoder {
    decoder: Decoder,
}

impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        let decoder = Decoder::new(SampleRate::Hz48000, Channels::Mono)
            .map_err(|e| format!("Failed to create Opus decoder: {}", e))?;
        Ok(OpusDecoder { decoder })
    }

    pub fn decode(
        &mut self,
        opus_data: &[u8],
        output: &mut [i16; FRAME_SIZE],
    ) -> Result<usize, String> {
        // Packet::try_from fails on empty slices; treat that as packet loss (pass None).
        let packet = if opus_data.is_empty() {
            None
        } else {
            Some(
                Packet::try_from(opus_data)
                    .map_err(|e| format!("Invalid Opus packet: {}", e))?,
            )
        };

        let mut_signals = MutSignals::try_from(output.as_mut_slice())
            .map_err(|e| format!("MutSignals error: {}", e))?;

        self.decoder
            .decode(packet, mut_signals, false)
            .map_err(|e| format!("Opus decode error: {}", e))
    }

    /// Decode using Forward Error Correction: pass the NEXT packet's data
    /// to recover a lost packet. The Opus encoder embeds redundant data from
    /// the previous frame, so decoding packet N+1 with fec=true reconstructs
    /// an approximation of lost packet N.
    pub fn decode_fec(
        &mut self,
        next_packet_data: &[u8],
        output: &mut [i16; FRAME_SIZE],
    ) -> Result<usize, String> {
        let packet = Packet::try_from(next_packet_data)
            .map_err(|e| format!("Invalid Opus packet for FEC: {}", e))?;
        let mut_signals = MutSignals::try_from(output.as_mut_slice())
            .map_err(|e| format!("MutSignals error: {}", e))?;
        self.decoder
            .decode(Some(packet), mut_signals, true)
            .map_err(|e| format!("Opus FEC decode error: {}", e))
    }

    /// Back to the state of a new decoder (`OPUS_RESET_STATE`). Allocates nothing.
    pub fn reset(&mut self) {
        use audiopus::coder::GenericCtl;
        let _ = self.decoder.reset_state();
    }
}
