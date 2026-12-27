//! Zero-disk streaming `.dcdvr` segment decoder for Live Stream Rewind.
//!
//! Parses standalone `.dcdvr` segments served by the community server's
//! `GET /dvr/segment` endpoint (`"DCDVR1\0\0"` magic + 19-byte-header records
//! carrying absolute monotonic `ts_us`), reassembles video fragments + XOR FEC
//! via [`VideoReceiver`], and decrypts MLS-sealed `VIDEO_SEALED` and
//! `STREAM_AUDIO_SEALED` payloads using the client's rolling [`ClipEpochArchive`].
//!
//! Strictly ignores channel voice records (`AUDIO_SEALED` / `AUDIO`) so Live
//! Rewind never replays past voice chat over live conversation.

use std::collections::HashMap;
use std::sync::Arc;

use super::frame_crypto::{
    open_audio_with_exporter, open_video_frame_with_exporter, Kind,
    PACKET_TYPE_STREAM_AUDIO_SEALED, PACKET_TYPE_VIDEO_SEALED,
};
use super::packet::{UdpAudioPacket, PACKET_TYPE_STREAM_AUDIO};
use super::video_packet::{
    FecFragment, VideoFragment, PACKET_TYPE_FEC, PACKET_TYPE_VIDEO, WIRE_DESCRIPTION_MAGIC,
};
use super::video_receiver::VideoReceiver;

/// Decrypted encoded video frame from a DVR segment (ready for `decibell-video` `TimedFrame`).
#[derive(Clone)]
pub struct DecodedDvrVideoFrame {
    pub frame_id: u32,
    pub pts_us: i64,
    pub is_keyframe: bool,
    pub codec: u8,
    pub data: Arc<[u8]>,
    pub description: Option<Arc<[u8]>>,
}

/// Decrypted stereo Opus stream-audio packet from a DVR segment.
#[derive(Clone)]
pub struct DecodedDvrAudioPacket {
    pub pts_us: i64,
    pub seq: u16,
    pub opus: Vec<u8>,
}

/// One decoded 2 s DVR segment (kept compressed in the client's ephemeral 64 MiB LRU).
#[derive(Clone)]
pub struct DecodedDvrSegment {
    pub seq: u64,
    pub start_us: i64,
    pub end_us: i64,
    pub sealed: bool,
    pub video: Vec<DecodedDvrVideoFrame>,
    pub audio: Vec<DecodedDvrAudioPacket>,
    /// Approximate heap footprint in bytes for bounded LRU eviction.
    pub approx_bytes: usize,
}

/// Stateful `.dcdvr` segment decoder. Keeping one instance across consecutive
/// sequential segments allows video frames whose UDP fragments straddle a
/// segment boundary to reassemble cleanly; call [`Self::reset`] before a
/// non-contiguous seek.
pub struct DvrStreamDecoder {
    receiver: VideoReceiver,
}

impl Default for DvrStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl DvrStreamDecoder {
    pub fn new() -> Self {
        Self {
            receiver: VideoReceiver::new(),
        }
    }

    pub fn reset(&mut self) {
        self.receiver = VideoReceiver::new();
    }

    /// Parse and decrypt one standalone `.dcdvr` segment buffer.
    pub fn decode_segment(
        &mut self,
        seq: u64,
        sealed: bool,
        raw_dcdvr: &[u8],
        epoch_map: &HashMap<u32, [u8; 32]>,
    ) -> Result<DecodedDvrSegment, String> {
        if raw_dcdvr.len() < 8 || &raw_dcdvr[0..8] != b"DCDVR1\0\0" {
            return Err("Invalid DVR segment header.".into());
        }

        let mut video = Vec::new();
        let mut audio = Vec::new();
        let mut ready = Vec::new();
        let mut start_us = i64::MAX;
        let mut end_us = i64::MIN;
        let mut approx_bytes: usize = 256;

        let mut pos = 8usize;
        while pos + 19 <= raw_dcdvr.len() {
            let hdr = &raw_dcdvr[pos..pos + 19];
            pos += 19;
            let ts_us = i64::from_le_bytes(hdr[0..8].try_into().unwrap());
            let pkt_type = hdr[8];
            let len = u16::from_le_bytes([hdr[17], hdr[18]]) as usize;
            if len == 0 || pos + len > raw_dcdvr.len() {
                break;
            }
            let raw = &raw_dcdvr[pos..pos + len];
            pos += len;

            if ts_us < start_us {
                start_us = ts_us;
            }
            if ts_us > end_us {
                end_us = ts_us;
            }

            match pkt_type {
                PACKET_TYPE_VIDEO_SEALED | PACKET_TYPE_VIDEO | PACKET_TYPE_FEC => {
                    if pkt_type == PACKET_TYPE_FEC {
                        if let Some(fec) = FecFragment::parse(raw) {
                            self.receiver.process_fec(&fec, &mut ready);
                        }
                    } else if let Some(frag) = VideoFragment::parse(raw) {
                        self.receiver.process_fragment(&frag, &mut ready);
                    }
                    for frame in ready.drain(..) {
                        let plain_bytes = if pkt_type == PACKET_TYPE_VIDEO {
                            frame.data.to_vec()
                        } else {
                            let bytes: &[u8] = &frame.data;
                            if bytes.len() < 4 {
                                continue;
                            }
                            let epoch = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                            let Some(exporter) = epoch_map.get(&epoch) else {
                                continue;
                            };
                            let Some(opened) = open_video_frame_with_exporter(
                                exporter,
                                &frame.streamer_id,
                                frame.frame_id,
                                frame.is_keyframe,
                                frame.codec,
                                bytes,
                            ) else {
                                continue;
                            };
                            opened
                        };

                        let (data, description) = if plain_bytes.len() >= 8
                            && plain_bytes[0..4] == WIRE_DESCRIPTION_MAGIC
                        {
                            let desc_len =
                                u32::from_be_bytes(plain_bytes[4..8].try_into().unwrap()) as usize;
                            if 8 + desc_len <= plain_bytes.len() {
                                (
                                    Arc::<[u8]>::from(&plain_bytes[8 + desc_len..]),
                                    Some(Arc::<[u8]>::from(&plain_bytes[8..8 + desc_len])),
                                )
                            } else {
                                (Arc::<[u8]>::from(plain_bytes.as_slice()), None)
                            }
                        } else {
                            (Arc::<[u8]>::from(plain_bytes.as_slice()), None)
                        };

                        approx_bytes += std::mem::size_of::<DecodedDvrVideoFrame>()
                            + data.len()
                            + description.as_ref().map_or(0, |d| d.len());
                        video.push(DecodedDvrVideoFrame {
                            frame_id: frame.frame_id,
                            pts_us: ts_us,
                            is_keyframe: frame.is_keyframe,
                            codec: frame.codec,
                            data,
                            description,
                        });
                    }
                }
                PACKET_TYPE_STREAM_AUDIO_SEALED | PACKET_TYPE_STREAM_AUDIO => {
                    let Some(pkt) = UdpAudioPacket::from_bytes(raw) else {
                        continue;
                    };
                    let sender_str = pkt.sender_id_str();
                    let payload = pkt.payload_data();
                    let opus = if pkt_type == PACKET_TYPE_STREAM_AUDIO {
                        payload.to_vec()
                    } else {
                        if payload.len() < 4 {
                            continue;
                        }
                        let epoch = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let Some(exporter) = epoch_map.get(&epoch) else {
                            continue;
                        };
                        let Some(opened) = open_audio_with_exporter(
                            exporter,
                            Kind::StreamAudio,
                            &sender_str,
                            pkt.sequence,
                            payload,
                        ) else {
                            continue;
                        };
                        opened
                    };
                    if !opus.is_empty() {
                        approx_bytes += std::mem::size_of::<DecodedDvrAudioPacket>() + opus.len();
                        audio.push(DecodedDvrAudioPacket {
                            pts_us: ts_us,
                            seq: pkt.sequence,
                            opus,
                        });
                    }
                }
                _ => {
                    // Never decode channel voice (AUDIO / AUDIO_SEALED) in live rewind.
                }
            }
        }

        if start_us == i64::MAX {
            start_us = 0;
            end_us = 0;
        }

        Ok(DecodedDvrSegment {
            seq,
            start_us,
            end_us,
            sealed,
            video,
            audio,
            approx_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::frame_crypto::{
        AudioSealer, EpochKeys, KeyRing, seal_video_frame, PACKET_TYPE_AUDIO_SEALED,
    };
    use crate::media::video_packet::{UdpVideoPacket, CODEC_H264_HW};

    fn append_rec(buf: &mut Vec<u8>, ts_us: i64, pkt_type: u8, sender_uid: i64, raw: &[u8]) {
        buf.extend_from_slice(&ts_us.to_le_bytes());
        buf.push(pkt_type);
        buf.extend_from_slice(&sender_uid.to_le_bytes());
        buf.extend_from_slice(&(raw.len() as u16).to_le_bytes());
        buf.extend_from_slice(raw);
    }

    #[test]
    fn decodes_sealed_video_and_stream_audio_and_ignores_voice() {
        let exporter = [0x42u8; 32];
        let mut epoch_map = HashMap::new();
        epoch_map.insert(7u32, exporter);

        let keys = EpochKeys::derive(7, &exporter, &["100".into()]);
        let ring = KeyRing::empty("100").rotated(keys);

        let mut dcdvr = b"DCDVR1\0\0".to_vec();

        // Sealed keyframe video packet.
        let sealed_vid = seal_video_frame(&ring, 55, 1, true, CODEC_H264_HW, b"\x00\x00\x00\x01\x65hello")
            .expect("seal video");
        let mut vpkt = UdpVideoPacket::new_with_codec("100", 1, 0, 1, true, CODEC_H264_HW, &sealed_vid);
        vpkt.packet_type = PACKET_TYPE_VIDEO_SEALED;
        append_rec(&mut dcdvr, 1_000_000, PACKET_TYPE_VIDEO_SEALED, 100, &vpkt.to_bytes());

        // Sealed stream audio packet.
        let sealed_sa = AudioSealer::new(Kind::StreamAudio)
            .seal(&ring, 5, b"\xfc\x01\x02")
            .expect("seal sa");
        let sa_pkt = UdpAudioPacket::new_typed(PACKET_TYPE_STREAM_AUDIO_SEALED, "100", 5, &sealed_sa)
            .unwrap()
            .to_bytes();
        append_rec(&mut dcdvr, 1_020_000, PACKET_TYPE_STREAM_AUDIO_SEALED, 100, &sa_pkt);

        // Sealed voice audio packet (must be ignored by rewind decoder).
        let sealed_voice = AudioSealer::new(Kind::Voice)
            .seal(&ring, 6, b"\x00\xfc\x03")
            .expect("seal voice");
        let voice_pkt = UdpAudioPacket::new_typed(PACKET_TYPE_AUDIO_SEALED, "100", 6, &sealed_voice)
            .unwrap()
            .to_bytes();
        append_rec(&mut dcdvr, 1_040_000, PACKET_TYPE_AUDIO_SEALED, 100, &voice_pkt);

        let mut dec = DvrStreamDecoder::new();
        let seg = dec.decode_segment(1, true, &dcdvr, &epoch_map).expect("decode");
        assert_eq!(seg.video.len(), 1);
        assert!(seg.video[0].is_keyframe);
        assert_eq!(seg.video[0].pts_us, 1_000_000);
        assert_eq!(&*seg.video[0].data, b"\x00\x00\x00\x01\x65hello");
        assert_eq!(seg.audio.len(), 1);
        assert_eq!(seg.audio[0].pts_us, 1_020_000);
        assert_eq!(seg.audio[0].opus, b"\xfc\x01\x02");
    }
}
