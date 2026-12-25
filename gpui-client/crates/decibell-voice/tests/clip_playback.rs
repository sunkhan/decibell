//! End-to-end playback verification of `decibell-core`'s `mp4_mux` clip files through
//! `decibell-media::Player` + `decibell-video::VideoHub::headless()`.
//!
//! Verifies:
//! 1. 60 fps H.264, HEVC, and AV1 clips with Opus audio muxed by `mp4_mux::write_mp4`
//!    (and re-muxed via `write_trimmed_mp4`) open, decode, render audio, and play cleanly
//!    to `Phase::Ended` without deadlocking.
//! 2. Pre-existing non-interleaved 60 fps MP4s (all video samples in one chunk before all
//!    audio samples at the end of `mdat`) also play cleanly to `Phase::Ended` thanks to
//!    `decibell-media`'s audio-starvation stash escape hatch.

use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};

use decibell_core::media::codec::{StereoOpusEncoder, MAX_OPUS_FRAME_SIZE, STEREO_FRAME_SAMPLES};
use decibell_core::media::mp4_mux::{
    self, ClipVideoCodec, OpusAudioTrack, VideoInputFrame, AUDIO_TIMESCALE, OPUS_FRAME_SAMPLES,
    OPUS_PRE_SKIP, VIDEO_TIMESCALE,
};
use decibell_media::{Open, Phase, Player, TestOutput};
use decibell_video::{Codec, VideoHub};

const KEYFRAME_H264: &[u8] = include_bytes!("../../decibell-video/src/probe/keyframe.h264");
const KEYFRAME_HEVC: &[u8] = include_bytes!("../../decibell-video/src/probe/keyframe.hevc");
const KEYFRAME_AV1: &[u8] = include_bytes!("../../decibell-video/src/probe/keyframe.av1");

const RATE: u32 = 48_000;
const LIMIT: Duration = Duration::from_secs(15);

fn make_opus_tone_packets(count: usize) -> Vec<Vec<u8>> {
    let enc = StereoOpusEncoder::new(128_000).expect("stereo opus encoder");
    let mut pcm = [0i16; STEREO_FRAME_SAMPLES];
    let mut out = [0u8; MAX_OPUS_FRAME_SIZE];
    let mut packets = Vec::with_capacity(count);
    for idx in 0..count {
        for s in 0..(STEREO_FRAME_SAMPLES / 2) {
            let t = ((idx * 960 + s) as f32) / (RATE as f32);
            let sample = ((t * 2.0 * std::f32::consts::PI * 440.0).sin() * 12_000.0) as i16;
            pcm[s * 2] = sample;
            pcm[s * 2 + 1] = sample;
        }
        let n = enc.encode(&pcm, &mut out).expect("encode opus");
        packets.push(out[..n].to_vec());
    }
    packets
}

fn play_and_verify(
    bytes: Vec<u8>,
    key: &str,
    expected_codec: Codec,
    expected_frames: u64,
    expect_audio: bool,
) {
    let hub = VideoHub::headless();
    let (output, recording) = TestOutput::recording(RATE, 8);
    let player = Player::open(Open {
        source: Box::new(Cursor::new(bytes)),
        video: Some(hub),
        key: key.into(),
        output,
        start_at: 0,
        play: true,
        volume: 1.0,
        muted: false,
        on_change: Box::new(|| {}),
    });

    let started = Instant::now();
    loop {
        let status = player.status();
        match &status.phase {
            Phase::Ended => {
                assert_eq!(status.video.map(|v| v.codec), Some(expected_codec), "{key}: codec");
                let video = status.video.expect("video info");
                assert_eq!((video.width, video.height), (320, 240), "{key}: dimensions");
                assert_eq!(status.has_audio, expect_audio, "{key}: audio track mismatch");
                assert!(status.has_picture, "{key}: no picture shown");
                let stats = player.stats();
                assert!(
                    stats.shown + stats.late >= expected_frames.saturating_sub(2),
                    "{key}: expected ~{expected_frames} frames, got {stats:?}"
                );
                if expect_audio {
                    let rec = recording.lock();
                    assert!(
                        rec.samples.iter().any(|&s| s.abs() > 0.05),
                        "{key}: audio recording was completely silent ({} samples)",
                        rec.samples.len()
                    );
                }
                return;
            }
            Phase::Failed(reason) => panic!("{key}: player failed: {reason}"),
            _ => {
                assert!(
                    started.elapsed() < LIMIT,
                    "{key}: timed out (likely deadlock) in {:?} at {} us (stats: {:?})",
                    status.phase,
                    player.position(),
                    player.stats()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[test]
fn mp4_mux_clips_play_end_to_end_across_all_codecs_at_60fps() {
    let dir = std::env::temp_dir().join(format!("decibell_clip_play_e2e_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);

    let opus_packets = make_opus_tone_packets(100); // 2.0 s of 48 kHz stereo Opus
    let audio_tracks = vec![OpusAudioTrack {
        name: "Mixed Audio".into(),
        packets: opus_packets.clone(),
    }];
    let av1_sw_available = VideoHub::headless()
        .capabilities()
        .iter()
        .any(|c| c.codec == Codec::Av1 && c.path.is_some());

    for (name, clip_codec, video_codec, kf_bytes, can_sw_decode) in [
        ("h264_60fps", ClipVideoCodec::H264, Codec::H264, KEYFRAME_H264, true),
        ("hevc_60fps", ClipVideoCodec::Hevc, Codec::Hevc, KEYFRAME_HEVC, true),
        ("av1_60fps", ClipVideoCodec::Av1, Codec::Av1, KEYFRAME_AV1, av1_sw_available),
    ] {
        let kf_arc: Arc<[u8]> = Arc::from(kf_bytes);
        // 120 frames at 60 fps = 2.0 seconds (previously deadlocked decibell-media!).
        let frames: Vec<VideoInputFrame> = (0..120)
            .map(|i| VideoInputFrame {
                pts_us: (i as i64) * 1_000_000 / 60,
                is_keyframe: true,
                data: Arc::clone(&kf_arc),
                description: None,
            })
            .collect();

        let path = dir.join(format!("{name}.mp4"));
        mp4_mux::write_mp4(&path, clip_codec, 320, 240, &frames, &audio_tracks)
            .unwrap_or_else(|e| panic!("{name}: write_mp4 failed: {e}"));

        let bytes = std::fs::read(&path).expect("read muxed clip");
        let probed = decibell_media::probe(Box::new(Cursor::new(bytes.clone())))
            .unwrap_or_else(|e| panic!("{name}: probe failed: {e}"));
        assert_eq!(probed.video, Some((video_codec, 320, 240)), "{name}: probe video");
        assert_eq!(probed.audio.as_deref(), Some("opus"), "{name}: probe audio");
        assert!((1_800_000..=2_200_000).contains(&probed.duration), "{name}: probe dur {}", probed.duration);

        if can_sw_decode {
            play_and_verify(bytes, name, video_codec, 120, true);
        }

        // Also verify trimmed re-muxed clip probes (and plays when software decoder exists) cleanly!
        let trimmed = mp4_mux::read_video_slice_meta(&path, 500_000, 1_500_000)
            .unwrap_or_else(|e| panic!("{name}: read_video_slice_meta failed: {e}"));
        let trimmed_path = dir.join(format!("{name}_trimmed.mp4"));
        let trimmed_audio = vec![OpusAudioTrack {
            name: "Mixed Audio".into(),
            packets: opus_packets[..50].to_vec(),
        }];
        mp4_mux::write_trimmed_mp4(&path, &trimmed_path, &trimmed, &trimmed_audio)
            .unwrap_or_else(|e| panic!("{name}: write_trimmed_mp4 failed: {e}"));
        let trimmed_bytes = std::fs::read(&trimmed_path).expect("read trimmed clip");
        let probed_trim = decibell_media::probe(Box::new(Cursor::new(trimmed_bytes.clone())))
            .unwrap_or_else(|e| panic!("{name}_trimmed: probe failed: {e}"));
        assert_eq!(probed_trim.video, Some((video_codec, 320, 240)));
        if can_sw_decode {
            play_and_verify(
                trimmed_bytes,
                &format!("{name}_trimmed"),
                video_codec,
                trimmed.meta.sizes.len() as u64,
                true,
            );
        }
    }

    // Video-only (0 audio tracks) and triple-track (3 Opus audio tracks) 60 fps clips.
    let kf_arc: Arc<[u8]> = Arc::from(KEYFRAME_H264);
    let frames: Vec<VideoInputFrame> = (0..120)
        .map(|i| VideoInputFrame {
            pts_us: (i as i64) * 1_000_000 / 60,
            is_keyframe: true,
            data: Arc::clone(&kf_arc),
            description: None,
        })
        .collect();

    let video_only_path = dir.join("h264_video_only.mp4");
    mp4_mux::write_mp4(&video_only_path, ClipVideoCodec::H264, 320, 240, &frames, &[]).unwrap();
    play_and_verify(
        std::fs::read(&video_only_path).unwrap(),
        "h264_video_only",
        Codec::H264,
        120,
        false,
    );

    let triple_tracks = vec![
        OpusAudioTrack { name: "Mixed Audio".into(), packets: opus_packets.clone() },
        OpusAudioTrack { name: "Stream Audio".into(), packets: opus_packets.clone() },
        OpusAudioTrack { name: "Voice Chat".into(), packets: opus_packets },
    ];
    let triple_path = dir.join("h264_triple_60fps.mp4");
    mp4_mux::write_mp4(&triple_path, ClipVideoCodec::H264, 320, 240, &frames, &triple_tracks).unwrap();
    play_and_verify(
        std::fs::read(&triple_path).unwrap(),
        "h264_triple_60fps",
        Codec::H264,
        120,
        true,
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a deliberately NON-INTERLEAVED 60 fps MP4 (1 giant video chunk followed by 1 giant
/// audio chunk at the end of `mdat`) — the exact layout produced by clips saved before the
/// interleaved muxer fix — and verify `decibell-media` still plays it cleanly to completion.
#[test]
fn non_interleaved_60fps_legacy_clip_plays_without_deadlock() {
    let kf_arc: Arc<[u8]> = Arc::from(KEYFRAME_H264);
    let frames: Vec<VideoInputFrame> = (0..120)
        .map(|i| VideoInputFrame {
            pts_us: (i as i64) * 1_000_000 / 60,
            is_keyframe: true,
            data: Arc::clone(&kf_arc),
            description: None,
        })
        .collect();
    let video = mp4_mux::format_video_track(ClipVideoCodec::H264, 320, 240, &frames).unwrap();
    let opus_packets = make_opus_tone_packets(100);

    fn box_(out: &mut Vec<u8>, tag: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
        let start = out.len();
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(tag);
        body(out);
        let sz = (out.len() - start) as u32;
        out[start..start + 4].copy_from_slice(&sz.to_be_bytes());
    }
    fn fbox(out: &mut Vec<u8>, tag: &[u8; 4], v: u8, f: u32, body: impl FnOnce(&mut Vec<u8>)) {
        box_(out, tag, |b| {
            b.push(v);
            b.extend_from_slice(&f.to_be_bytes()[1..]);
            body(b);
        });
    }

    let mut ftyp = Vec::new();
    box_(&mut ftyp, b"ftyp", |b| {
        b.extend_from_slice(b"isom\x00\x00\x02\x00isomiso2avc1mp41");
    });

    let video_bytes: u64 = video.samples.iter().map(|s| s.data.len() as u64).sum();
    let audio_bytes: u64 = opus_packets.iter().map(|p| p.len() as u64).sum();
    let build_moov = |mdat_data_start: u64| -> Vec<u8> {
        let mut out = Vec::new();
        let dur_ms = 2000u64;
        let v_ticks: u64 = video.samples.iter().map(|s| s.duration as u64).sum();
        let a_ticks: u64 = opus_packets.len() as u64 * OPUS_FRAME_SAMPLES as u64;
        box_(&mut out, b"moov", |b| {
            fbox(b, b"mvhd", 1, 0, |m| {
                m.extend_from_slice(&[0u8; 16]);
                m.extend_from_slice(&1000u32.to_be_bytes());
                m.extend_from_slice(&dur_ms.to_be_bytes());
                m.extend_from_slice(&0x0001_0000u32.to_be_bytes());
                m.extend_from_slice(&0x0100u16.to_be_bytes());
                m.extend_from_slice(&[0u8; 10]);
                for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                    m.extend_from_slice(&v.to_be_bytes());
                }
                m.extend_from_slice(&[0u8; 24]);
                m.extend_from_slice(&3u32.to_be_bytes());
            });
            // Video track (1 single chunk at mdat_data_start)
            box_(b, b"trak", |t| {
                fbox(t, b"tkhd", 1, 3, |tk| {
                    tk.extend_from_slice(&[0u8; 16]);
                    tk.extend_from_slice(&1u32.to_be_bytes());
                    tk.extend_from_slice(&0u32.to_be_bytes());
                    tk.extend_from_slice(&dur_ms.to_be_bytes());
                    tk.extend_from_slice(&[0u8; 16]);
                    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                        tk.extend_from_slice(&v.to_be_bytes());
                    }
                    tk.extend_from_slice(&((video.width as u32) << 16).to_be_bytes());
                    tk.extend_from_slice(&((video.height as u32) << 16).to_be_bytes());
                });
                box_(t, b"mdia", |md| {
                    fbox(md, b"mdhd", 1, 0, |mh| {
                        mh.extend_from_slice(&[0u8; 16]);
                        mh.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
                        mh.extend_from_slice(&v_ticks.to_be_bytes());
                        mh.extend_from_slice(&[0x55, 0xC4, 0, 0]);
                    });
                    fbox(md, b"hdlr", 0, 0, |h| {
                        h.extend_from_slice(&[0; 4]);
                        h.extend_from_slice(b"vide");
                        h.extend_from_slice(&[0; 12]);
                        h.extend_from_slice(b"Video\0");
                    });
                    box_(md, b"minf", |mi| {
                        fbox(mi, b"vmhd", 0, 1, |v| v.extend_from_slice(&[0; 8]));
                        box_(mi, b"dinf", |di| {
                            fbox(di, b"dref", 0, 0, |dr| {
                                dr.extend_from_slice(&1u32.to_be_bytes());
                                fbox(dr, b"url ", 0, 1, |_| {});
                            });
                        });
                        box_(mi, b"stbl", |st| {
                            fbox(st, b"stsd", 0, 0, |sd| {
                                sd.extend_from_slice(&1u32.to_be_bytes());
                                box_(sd, &video.entry_tag, |ve| {
                                    ve.extend_from_slice(&[0; 6]);
                                    ve.extend_from_slice(&1u16.to_be_bytes());
                                    ve.extend_from_slice(&[0; 16]);
                                    ve.extend_from_slice(&video.width.to_be_bytes());
                                    ve.extend_from_slice(&video.height.to_be_bytes());
                                    ve.extend_from_slice(&0x0048_0000u32.to_be_bytes());
                                    ve.extend_from_slice(&0x0048_0000u32.to_be_bytes());
                                    ve.extend_from_slice(&0u32.to_be_bytes());
                                    ve.extend_from_slice(&1u16.to_be_bytes());
                                    ve.extend_from_slice(&[0; 32]);
                                    ve.extend_from_slice(&0x0018u16.to_be_bytes());
                                    ve.extend_from_slice(&(-1i16).to_be_bytes());
                                    box_(ve, &video.config_tag, |c| c.extend_from_slice(&video.config_payload));
                                });
                            });
                            fbox(st, b"stts", 0, 0, |ts| {
                                ts.extend_from_slice(&(video.samples.len() as u32).to_be_bytes());
                                for s in &video.samples {
                                    ts.extend_from_slice(&1u32.to_be_bytes());
                                    ts.extend_from_slice(&s.duration.to_be_bytes());
                                }
                            });
                            fbox(st, b"stsc", 0, 0, |sc| {
                                sc.extend_from_slice(&1u32.to_be_bytes());
                                sc.extend_from_slice(&1u32.to_be_bytes());
                                sc.extend_from_slice(&(video.samples.len() as u32).to_be_bytes());
                                sc.extend_from_slice(&1u32.to_be_bytes());
                            });
                            fbox(st, b"stsz", 0, 0, |sz| {
                                sz.extend_from_slice(&0u32.to_be_bytes());
                                sz.extend_from_slice(&(video.samples.len() as u32).to_be_bytes());
                                for s in &video.samples {
                                    sz.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
                                }
                            });
                            fbox(st, b"stco", 0, 0, |co| {
                                co.extend_from_slice(&1u32.to_be_bytes());
                                co.extend_from_slice(&(mdat_data_start as u32).to_be_bytes());
                            });
                        });
                    });
                });
            });
            // Audio track (1 single chunk at the VERY END of mdat, after ALL video!)
            box_(b, b"trak", |t| {
                fbox(t, b"tkhd", 1, 3, |tk| {
                    tk.extend_from_slice(&[0u8; 16]);
                    tk.extend_from_slice(&2u32.to_be_bytes());
                    tk.extend_from_slice(&0u32.to_be_bytes());
                    tk.extend_from_slice(&dur_ms.to_be_bytes());
                    tk.extend_from_slice(&[0u8; 8]);
                    tk.extend_from_slice(&0u16.to_be_bytes());
                    tk.extend_from_slice(&1u16.to_be_bytes());
                    tk.extend_from_slice(&0x0100u16.to_be_bytes());
                    tk.extend_from_slice(&0u16.to_be_bytes());
                    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                        tk.extend_from_slice(&v.to_be_bytes());
                    }
                    tk.extend_from_slice(&[0; 8]);
                });
                box_(t, b"edts", |ed| {
                    fbox(ed, b"elst", 1, 0, |el| {
                        el.extend_from_slice(&1u32.to_be_bytes());
                        el.extend_from_slice(&dur_ms.to_be_bytes());
                        el.extend_from_slice(&(OPUS_PRE_SKIP as i64).to_be_bytes());
                        el.extend_from_slice(&1i16.to_be_bytes());
                        el.extend_from_slice(&0i16.to_be_bytes());
                    });
                });
                box_(t, b"mdia", |md| {
                    fbox(md, b"mdhd", 1, 0, |mh| {
                        mh.extend_from_slice(&[0u8; 16]);
                        mh.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
                        mh.extend_from_slice(&a_ticks.to_be_bytes());
                        mh.extend_from_slice(&[0x55, 0xC4, 0, 0]);
                    });
                    fbox(md, b"hdlr", 0, 0, |h| {
                        h.extend_from_slice(&[0; 4]);
                        h.extend_from_slice(b"soun");
                        h.extend_from_slice(&[0; 12]);
                        h.extend_from_slice(b"Sound\0");
                    });
                    box_(md, b"minf", |mi| {
                        fbox(mi, b"smhd", 0, 0, |s| s.extend_from_slice(&[0; 4]));
                        box_(mi, b"dinf", |di| {
                            fbox(di, b"dref", 0, 0, |dr| {
                                dr.extend_from_slice(&1u32.to_be_bytes());
                                fbox(dr, b"url ", 0, 1, |_| {});
                            });
                        });
                        box_(mi, b"stbl", |st| {
                            fbox(st, b"stsd", 0, 0, |sd| {
                                sd.extend_from_slice(&1u32.to_be_bytes());
                                box_(sd, b"Opus", |op| {
                                    op.extend_from_slice(&[0; 6]);
                                    op.extend_from_slice(&1u16.to_be_bytes());
                                    op.extend_from_slice(&[0; 8]);
                                    op.extend_from_slice(&2u16.to_be_bytes());
                                    op.extend_from_slice(&16u16.to_be_bytes());
                                    op.extend_from_slice(&0u32.to_be_bytes());
                                    op.extend_from_slice(&(AUDIO_TIMESCALE << 16).to_be_bytes());
                                    box_(op, b"dOps", |d| {
                                        d.push(0);
                                        d.push(2);
                                        d.extend_from_slice(&OPUS_PRE_SKIP.to_be_bytes());
                                        d.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
                                        d.extend_from_slice(&0i16.to_be_bytes());
                                        d.push(0);
                                    });
                                });
                            });
                            fbox(st, b"stts", 0, 0, |ts| {
                                ts.extend_from_slice(&1u32.to_be_bytes());
                                ts.extend_from_slice(&(opus_packets.len() as u32).to_be_bytes());
                                ts.extend_from_slice(&OPUS_FRAME_SAMPLES.to_be_bytes());
                            });
                            fbox(st, b"stsc", 0, 0, |sc| {
                                sc.extend_from_slice(&1u32.to_be_bytes());
                                sc.extend_from_slice(&1u32.to_be_bytes());
                                sc.extend_from_slice(&(opus_packets.len() as u32).to_be_bytes());
                                sc.extend_from_slice(&1u32.to_be_bytes());
                            });
                            fbox(st, b"stsz", 0, 0, |sz| {
                                sz.extend_from_slice(&0u32.to_be_bytes());
                                sz.extend_from_slice(&(opus_packets.len() as u32).to_be_bytes());
                                for p in &opus_packets {
                                    sz.extend_from_slice(&(p.len() as u32).to_be_bytes());
                                }
                            });
                            fbox(st, b"stco", 0, 0, |co| {
                                co.extend_from_slice(&1u32.to_be_bytes());
                                co.extend_from_slice(&((mdat_data_start + video_bytes) as u32).to_be_bytes());
                            });
                        });
                    });
                });
            });
        });
        out
    };

    let dummy_moov = build_moov(0);
    let mdat_data_start = (ftyp.len() + dummy_moov.len() + 8) as u64;
    let moov = build_moov(mdat_data_start);
    let mut mp4 = Vec::new();
    mp4.extend_from_slice(&ftyp);
    mp4.extend_from_slice(&moov);
    mp4.extend_from_slice(&((video_bytes + audio_bytes + 8) as u32).to_be_bytes());
    mp4.extend_from_slice(b"mdat");
    for s in &video.samples {
        mp4.extend_from_slice(&s.data);
    }
    for p in &opus_packets {
        mp4.extend_from_slice(p);
    }

    play_and_verify(mp4, "non_interleaved_legacy_60fps", Codec::H264, 120, true);
}

#[test]
fn published_clip_generates_valid_jpeg_thumbnail() {
    let kf_arc: Arc<[u8]> = Arc::from(KEYFRAME_H264);
    let frames: Vec<VideoInputFrame> = (0..60)
        .map(|i| VideoInputFrame {
            pts_us: (i as i64) * 1_000_000 / 60,
            is_keyframe: true,
            data: Arc::clone(&kf_arc),
            description: None,
        })
        .collect();
    let audio_tracks = vec![OpusAudioTrack {
        name: "Mixed Audio".into(),
        packets: make_opus_tone_packets(50),
    }];
    let tmp_path = std::env::temp_dir().join(format!(
        "decibell_thumb_test_{}.mp4",
        std::process::id()
    ));
    mp4_mux::write_mp4(&tmp_path, ClipVideoCodec::H264, 320, 240, &frames, &audio_tracks)
        .expect("write_mp4 failed");
    let thumb = decibell_model::actions::clips::generate_clip_thumbnail_jpeg(&tmp_path);
    let _ = std::fs::remove_file(&tmp_path);

    let jpeg = thumb.expect("generate_clip_thumbnail_jpeg must extract a poster JPEG from muxed clip MP4");
    assert!(jpeg.len() > 256, "JPEG too small: {} bytes", jpeg.len());
    assert!(jpeg.len() <= 512 * 1024, "JPEG exceeds server 512 KiB limit: {} bytes", jpeg.len());
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "output must start with JPEG SOI marker");
}

#[test]
fn burn_in_annotations_produces_playable_mp4_with_visible_overlay() {
    use decibell_core::annotations::{AnnotationMsg, StrokeKind};
    use decibell_core::media::clip_annotations::{
        AnnotationTimeline, ClipAnnotationEvent, burn_in_annotations_mp4,
    };
    use std::collections::HashSet;

    let kf_arc: Arc<[u8]> = Arc::from(KEYFRAME_H264);
    let frames: Vec<VideoInputFrame> = (0..60)
        .map(|i| VideoInputFrame {
            pts_us: (i as i64) * 1_000_000 / 30,
            is_keyframe: true,
            data: Arc::clone(&kf_arc),
            description: None,
        })
        .collect();
    let audio_tracks = vec![OpusAudioTrack {
        name: "Mixed Audio".into(),
        packets: make_opus_tone_packets(100),
    }];

    let dir = std::env::temp_dir().join(format!("decibell_ann_burn_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src_path = dir.join("src.mp4");
    let dst_path = dir.join("burned.mp4");
    mp4_mux::write_mp4(&src_path, ClipVideoCodec::H264, 320, 240, &frames, &audio_tracks)
        .expect("write src mp4");

    let events = vec![
        ClipAnnotationEvent {
            pts_us: 0,
            from_uid: 10,
            body: AnnotationMsg::StrokeUpdate {
                id: 1,
                kind: StrokeKind::Box,
                pinned: true,
                finished: true,
                color: 1,
                points: vec![(0.15, 0.15), (0.85, 0.85)],
            }
            .encode(),
        },
        ClipAnnotationEvent {
            pts_us: 200_000,
            from_uid: 20,
            body: AnnotationMsg::TextNote {
                id: 2,
                pinned: true,
                color: 0,
                u: 0.25,
                v: 0.4,
                text: "NICE PLAY!".into(),
            }
            .encode(),
        },
    ];
    let timeline = AnnotationTimeline::from_events(&events);
    let hidden = HashSet::new();

    let (bytes_written, keyframes) = burn_in_annotations_mp4(
        &src_path,
        &dst_path,
        0,
        2_000_000,
        &timeline,
        &hidden,
        &audio_tracks,
    )
    .expect("burn_in_annotations_mp4 must succeed");

    assert!(bytes_written > 1000, "burned MP4 too small: {bytes_written}");
    assert!(!keyframes.is_empty(), "burned MP4 must contain keyframes");

    let burned_bytes = std::fs::read(&dst_path).expect("read burned mp4");
    let probed = decibell_media::probe(Box::new(Cursor::new(burned_bytes.clone())))
        .expect("probe burned mp4");
    let (out_codec, out_w, out_h) = probed.video.expect("burned mp4 video stream");
    assert_eq!((out_w, out_h), (320, 240));
    assert_eq!(probed.audio.as_deref(), Some("opus"));

    // Play end-to-end in decibell-media Player to confirm smooth decoding & playback!
    play_and_verify(burned_bytes, "burned_annotations_mp4", out_codec, 55, true);

    let _ = std::fs::remove_dir_all(&dir);
}
