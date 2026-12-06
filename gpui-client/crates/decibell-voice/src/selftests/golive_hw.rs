//! Go Live through this machine's hardware encoder (PARITY 8.2, audit 2 D-3). Every other Go Live
//! self-test forces the software encoder; this one forces NVENC (`DECIBELL_ENCODER=nvenc`), so
//! the Linux NVENC path the owner's `e2fd1b3a` changed runs in a test: the capture buffers NVENC
//! reads in place, its 2 / 3 input surfaces, the two-buffer capture pool, the depth-one capture
//! queue, the cached probe. The source is never the desktop: a test pattern behind a fake
//! ScreenCast portal on a private bus.
//!
//! - `voice-golive-nvenc`: Go Live at the source's size (1280×720) and 60 fps: encoded by NVENC,
//!   announced to perf4 in Lounge; our preview decodes it; over 6 s the encoder sends what the
//!   capture hands it (at least 95 %), with no encode error; stopped, the peer sees it end. Skips
//!   where the probe finds no NVENC.
//!
//! A resize of the source mid-stream is not part of it: GStreamer's `pipewiresink` (the test
//! source) can't renegotiate its format once connected (the pipeline stops), so no test source
//! here can do what a compositor does when a shared window is resized. The encoder's side of a
//! size change (the scaled route, then the zero-copy one again, from the pooled buffers) is the
//! core's `nvenc_reads_pooled_captures_in_place_and_hands_them_back`; the PipeWire side is the
//! owner's (PARITY 8.2).
//!
//! Measurement (audit 2, D-13): `DECIBELL_GOLIVE_SOURCE=<W>x<H>@<fps>` makes the source that size
//! and rate, and `DECIBELL_GOLIVE_MEASURE=<kbps>` replaces the checks with one Go Live at the
//! source's size and rate and that bitrate: 3 s to settle, then 10 s counted (`MEASURE` line:
//! frames captured / skipped / encoded / sent, the encode time per frame, what pacing costs the
//! encoder thread, and the bytes sent a second split into picture and parity: a11);
//! `DECIBELL_GOLIVE_HOLD=<s>` keeps it live that much longer (for a CPU measurement from
//! outside); `DECIBELL_GOLIVE_PATTERN=snow` makes the source noise, which no bitrate is enough
//! for, so the encoder runs at its target and the bytes sent can be held against the chosen
//! bitrate (the default moving ball codes to a few hundred kbps whatever is chosen).

use std::time::Duration;

use decibell_core::media::stream_counters::{self, StreamCounters};
use decibell_model::live::voice::VideoCodec;
use decibell_model::live::voice::go_live::{StreamQuality, StreamResolution};

use super::*;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-golive-nvenc", about: about("voice-golive-nvenc"), run: |cx| Box::pin(parent_nvenc(cx)) }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-golive-nvenc", about: "(in the app) Go Live on NVENC", run: |cx| Box::pin(check_nvenc(cx)) }]
}

async fn parent_nvenc(cx: TestCx) -> Result<()> {
    let have = |program: &str, args: &[&str]| {
        Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    for (program, args, what) in [
        ("python3", &["-I", "-c", "import dbus, gi"][..], "python3 with dbus-python and PyGObject"),
        ("gst-inspect-1.0", &["pipewiresink"][..], "GStreamer's pipewiresink"),
        ("pw-cli", &["--version"][..], "pw-cli"),
        ("dbus-daemon", &["--version"][..], "dbus-daemon"),
    ] {
        if !have(program, args) {
            cx.log(format_args!("SKIP: {what} is missing (the fake portal and the test source need it)"));
            return Ok(());
        }
    }
    if stack()?.is_none() {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    }
    let (w, h, fps) = source_size();
    let rig = GoLiveRig::start_sized(w, h, fps)?;
    cx.log(format_args!("rig: a private bus, the test pattern at {w}x{h} {fps} fps as PipeWire node {}, the fake portal", rig.node));
    let result = parent_env(cx.clone(), "voice-golive-nvenc", ACCOUNT, rig.env_encoder("nvenc")).await;
    for line in rig.portal_log().lines() {
        cx.log(format_args!("│ {line}"));
    }
    drop(rig);
    cx.log("rig stopped (portal, test source, bus)");
    result
}

/// The counters' differences over a window.
fn since(b: StreamCounters, a: StreamCounters) -> StreamCounters {
    StreamCounters {
        captured: b.captured - a.captured,
        capture_skipped: b.capture_skipped - a.capture_skipped,
        encoded: b.encoded - a.encoded,
        repeated: b.repeated - a.repeated,
        sent: b.sent - a.sent,
        encode_errors: b.encode_errors - a.encode_errors,
        encode_ns: b.encode_ns - a.encode_ns,
        paced_frames: b.paced_frames - a.paced_frames,
        paced_sleep_ns: b.paced_sleep_ns - a.paced_sleep_ns,
        send_ns: b.send_ns - a.send_ns,
        wire_bytes: b.wire_bytes - a.wire_bytes,
        parity_bytes: b.parity_bytes - a.parity_bytes,
        last_width: b.last_width,
        last_height: b.last_height,
        nacks_sent: b.nacks_sent - a.nacks_sent,
        keyframe_requests_sent: b.keyframe_requests_sent - a.keyframe_requests_sent,
        nacks_received: b.nacks_received - a.nacks_received,
        resent: b.resent - a.resent,
        resend_refused: b.resend_refused - a.resend_refused,
    }
}

fn describe(c: &StreamCounters, secs: f64) -> String {
    let per = |n: u64| n as f64 / secs;
    let ms = |ns: u64, n: u64| if n == 0 { 0.0 } else { ns as f64 / n as f64 / 1e6 };
    let kbps = |bytes: u64| bytes as f64 * 8.0 / 1000.0 / secs;
    let picture_bytes = c.wire_bytes.saturating_sub(c.parity_bytes);
    format!(
        "captured {:.1}/s (skipped at the queue {:.1}/s), encoded {:.1}/s ({} repeats), sent {:.1}/s, {} encode errors; \
         wire {:.0} B/s ({:.0} kbps: picture {:.0} B/s / {:.0} kbps, parity {:.0} B/s / {:.0} kbps); \
         nacks {} (resent {}, refused {}); \
         encode {:.2} ms a frame; send {:.2} ms a frame, of which pacing sleeps {:.2} ms ({} of {} frames paced); capture {}x{}",
        per(c.captured),
        per(c.capture_skipped),
        per(c.encoded),
        c.repeated,
        per(c.sent),
        c.encode_errors,
        per(c.wire_bytes),
        kbps(c.wire_bytes),
        per(picture_bytes),
        kbps(picture_bytes),
        per(c.parity_bytes),
        kbps(c.parity_bytes),
        c.nacks_received,
        c.resent,
        c.resend_refused,
        ms(c.encode_ns, c.encoded),
        ms(c.send_ns, c.sent),
        ms(c.paced_sleep_ns, c.sent),
        c.paced_frames,
        c.sent,
        c.last_width,
        c.last_height,
    )
}

/// The test source's size and rate: `DECIBELL_GOLIVE_SOURCE` (`WxH@fps`), else 1280x720 at 60.
fn source_size() -> (u32, u32, u32) {
    std::env::var("DECIBELL_GOLIVE_SOURCE")
        .ok()
        .and_then(|v| {
            let (size, fps) = v.split_once('@')?;
            let (w, h) = size.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?, fps.parse().ok()?))
        })
        .unwrap_or((1280, 720, 60))
}

async fn check_nvenc(cx: TestCx) -> Result<()> {
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let me = me(&cx)?;
    cx.update(|_, cx| crate::codecs::ensure_caps(cx))?;
    wait_for(&cx, Duration::from_secs(30), "the encoder caps", |cx| crate::codecs::Encoders::global(cx).read(cx).loaded).await?;
    let caps = cx.update(|_, cx| crate::codecs::Encoders::global(cx).read(cx).caps.clone())?;
    if caps.is_empty() || caps.iter().all(|c| !c.hardware) {
        cx.log("SKIP: voice-golive-nvenc: the probe found no NVENC encoder on this machine (DECIBELL_ENCODER=nvenc)");
        leave(&cx).await?;
        return Ok(());
    }
    for c in &caps {
        cx.log(format_args!("encoder: {} on {} (hardware {}), ≤ {}x{} at {} fps", c.codec.human_name(), c.label, c.hardware, c.max_width, c.max_height, c.max_fps));
    }
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "print", "joined",
        "wait", "stream", ACCOUNT, "any", "print", "saw-stream",
        "wait", "stream-gone", ACCOUNT, "print", "saw-end",
        "wait-file", "@cue:quit", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "MARK joined", Duration::from_secs(60)).await?;

    if let Ok(kbps) = std::env::var("DECIBELL_GOLIVE_MEASURE") {
        let kbps: u32 = kbps.parse().context("DECIBELL_GOLIVE_MEASURE: a bitrate in kbps")?;
        measure(&cx, &peer, kbps).await?;
        peer.cue("quit")?;
        leave(&cx).await?;
        return Ok(());
    }

    // The source's size, 60 fps, Auto codec, no sound.
    set_stream(&cx, StreamResolution::Source, 60, 6_000)?;
    // One Go Live: the fake portal hands every session the same PipeWire node, and a second
    // session on it gets one frame and then nothing (with the software encoder too: a test
    // source that serves one consumer; a real portal makes a node per session).
    let round = "Go Live";
    let live = go_live_and_wait(&cx).await?;
    ensure!(live.encoder.as_ref().contains("NVENC"), "{round}: the stream's encoder is {:?}, not NVENC", live.encoder);
    ensure!((live.width, live.height) == (1280, 720), "{round}: encodes at {}x{}", live.width, live.height);
    peer.wait_line(&cx, "MARK saw-stream", Duration::from_secs(15)).await?;
    cx.log(format_args!("{round}: the peer sees our stream"));
    // Our preview decodes what NVENC makes.
    cx.update(|_, cx| actions::voice::focus_stream(me, cx))?;
    let state = move |cx: &mut App| crate::video_events::StreamStates::global(cx).read(cx).get(me);
    wait_for(&cx, Duration::from_secs(15), "our preview's first picture", move |cx| state(cx).picture.is_some()).await?;
    let hub = cx.update(|_, cx| decibell_video::VideoHub::global(cx))?;
    let preview = hub.stream(&me.to_string());
    window(&cx, &preview, round).await?;
    cx.update(|_, cx| actions::voice::stop_watching_stream(me, cx))?;
    cx.update(|_, cx| actions::voice::stop_stream(cx))?;
    peer.wait_line(&cx, "MARK saw-end", Duration::from_secs(15)).await?;
    cx.log(format_args!("{round}: stopped, the peer saw the stream end"));
    cx.sleep(Duration::from_millis(500)).await;
    peer.cue("quit")?;
    leave(&cx).await?;
    Ok(())
}

/// 6 s of the stream: the encoder sends what the capture hands it, without an error, and the
/// preview decodes it.
async fn window(cx: &TestCx, preview: &decibell_video::Stream, label: &str) -> Result<StreamCounters> {
    cx.sleep(Duration::from_secs(1)).await;
    let (a, pa) = (stream_counters::snapshot(), preview.stats());
    cx.sleep(Duration::from_secs(6)).await;
    let (c, pb) = (since(stream_counters::snapshot(), a), preview.stats());
    let decoded = (pb.decoded - pa.decoded) as f64 / 6.0;
    cx.log(format_args!("{label}: {}; the preview decoded {decoded:.1}/s, {} decoder errors", describe(&c, 6.0), pb.errors - pa.errors));
    ensure!(c.encode_errors == 0, "{label}: {} encode errors", c.encode_errors);
    ensure!(c.captured >= 6 * 50, "{label}: the capture handed over {} frames in 6 s of a 60 fps source", c.captured);
    ensure!(c.sent as f64 >= (c.captured as f64) * 0.95, "{label}: {} sent of {} captured", c.sent, c.captured);
    ensure!(pb.errors == pa.errors, "{label}: the preview's decoder reported errors");
    ensure!(decoded > 30.0, "{label}: the preview decoded {decoded:.1} pictures/s");
    Ok(c)
}

fn set_stream(cx: &TestCx, resolution: StreamResolution, fps: u32, kbps: u32) -> Result<()> {
    cx.update(|_, cx| {
        actions::voice::update_stream_settings(
            |s| {
                s.share_audio = false;
                s.enforced_codec = VideoCodec::Unknown;
                s.resolution = resolution;
                s.fps = fps;
                s.quality = StreamQuality::Custom;
                s.video_bitrate_kbps = kbps;
            },
            cx,
        )
    })
}

async fn go_live_and_wait(cx: &TestCx) -> Result<decibell_model::live::voice::streams::LiveStream> {
    use decibell_model::live::voice::streams::OwnStreamPhase;
    cx.update(|_, cx| actions::voice::go_live(cx))?;
    let t = wait_for(cx, Duration::from_secs(30), "the stream to go live", |cx| {
        let o = model(cx).live.voice.own_stream.read(cx);
        o.is_live() || (o.phase == OwnStreamPhase::Idle && o.error.is_some())
    })
    .await?;
    let (live, error) = cx.update(|_, cx| {
        let o = model(cx).live.voice.own_stream.read(cx);
        (o.live().cloned(), o.error.clone())
    })?;
    let live = live.with_context(|| format!("Go Live failed: {error:?}"))?;
    cx.log(format_args!(
        "live {} ms after Go Live: {} on \"{}\", {}x{} at {} fps",
        t.as_millis(),
        live.codec.human_name(),
        live.encoder,
        live.width,
        live.height,
        live.fps
    ));
    Ok(live)
}

/// D-13: one Go Live at the source's size and rate and `kbps`, counted over 10 s.
async fn measure(cx: &TestCx, peer: &Peer, kbps: u32) -> Result<()> {
    let (w, h, fps) = source_size();
    let resolution = if (w, h) == (1920, 1080) { StreamResolution::P1080 } else { StreamResolution::Source };
    set_stream(cx, resolution, fps, kbps)?;
    let live = go_live_and_wait(cx).await?;
    peer.wait_line(cx, "MARK saw-stream", Duration::from_secs(15)).await?;
    cx.sleep(Duration::from_secs(3)).await;
    let a = stream_counters::snapshot();
    cx.sleep(Duration::from_secs(10)).await;
    let c = since(stream_counters::snapshot(), a);
    cx.log(format_args!("MEASURE {w}x{h}@{fps} {kbps} kbps via {} ({}x{}): {}", live.encoder, live.width, live.height, describe(&c, 10.0)));
    if let Some(hold) = std::env::var("DECIBELL_GOLIVE_HOLD").ok().and_then(|s| s.parse::<u64>().ok()) {
        cx.log(format_args!("HOLD live for {hold} s"));
        cx.sleep(Duration::from_secs(hold)).await;
    }
    cx.update(|_, cx| actions::voice::stop_stream(cx))?;
    peer.wait_line(cx, "MARK saw-end", Duration::from_secs(15)).await?;
    Ok(())
}
