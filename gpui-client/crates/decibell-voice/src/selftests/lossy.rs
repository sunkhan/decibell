//! A watched stream over a lossy link (PARITY 8.9, audit 2 D-12). `tc netem` needs root, so
//! the loss is made inside this app: the core's test seam (`decibell_core::media::impair`,
//! compiled only into development builds) loses, reorders and duplicates a share of the video
//! and parity datagrams this viewer receives, with a seeded generator. perf4 (headless) streams
//! a 1080p60 H.264 recording into Lounge as in `voice-watch`; the app watches it focused.
//!
//! - `voice-watch-lossy`: 2 % lost, 1 % reordered, 0.5 % duplicated. Over 20 s the viewer keeps
//!   presenting (every 2 s window has pictures, at least half the stream's rate overall), FEC
//!   rebuilds frames (counted), what FEC can't rebuild is asked for again as a keyframe, the
//!   decoder reports no error, and no frame is handed to it against a reference it never got.

use std::time::Duration;

use super::*;

/// What the seam does here: the owner's netem line from the audit (PARITY 8.9's owner check).
const IMPAIR: &str = "loss=0.02,reorder=0.01,dup=0.005,seed=20261204";

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-watch-lossy", about: about("voice-watch-lossy"), run: |cx| Box::pin(parent_lossy(cx)) }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-watch-lossy", about: "(in the app) a watched stream over a lossy link", run: |cx| Box::pin(check_lossy(cx)) }]
}

async fn parent_lossy(cx: TestCx) -> Result<()> {
    if decibell_core::media::impair::stats().is_none() {
        cx.log("SKIP: this build has no impairment seam (build with decibell-model/local-central)");
        return Ok(());
    }
    parent_env(cx, "voice-watch-lossy", ACCOUNT, vec![("DECIBELL_MEDIA_IMPAIR".into(), IMPAIR.into())]).await
}

async fn check_lossy(cx: TestCx) -> Result<()> {
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    let Some(_) = decibell_core::media::impair::stats() else {
        bail!("no impairment seam in the app the parent started");
    };
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let peer_uid = account_uid(PEER)?;
    let path = file.display().to_string();
    let peer = Peer::start(&steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file", &path, "print", "streaming",
        "wait-file", "@cue:stop", "stream-stop", "voice-leave", "logout",
    ]))?;
    peer.wait_line(&cx, "STREAMING", Duration::from_secs(60)).await?;
    wait_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    click_probe(&cx, &format!("stream-tile:{peer_uid}")).await?;
    let t = wait_for(&cx, Duration::from_secs(20), "the first picture over the lossy link", move |cx| {
        crate::video_events::StreamStates::global(cx).read(cx).get(peer_uid).picture.is_some()
    })
    .await?;
    let seam = decibell_core::media::impair::stats().context("the seam's counters")?;
    ensure!(seam.active, "DECIBELL_MEDIA_IMPAIR did not reach the core's receive path");
    cx.log(format_args!("first picture {} ms after the click, through the seam ({IMPAIR})", t.as_millis()));
    cx.sleep(Duration::from_secs(2)).await;

    let hub = cx.update(|_, cx| decibell_video::VideoHub::global(cx))?;
    let stream = hub.stream(&peer_uid.to_string());
    let (a, seam_a) = (stream.stats(), decibell_core::media::impair::stats().unwrap());
    let requests_a = decibell_core::media::stream_counters::snapshot();
    // Ten windows of 2 s: each must have pictures (the viewer never freezes for long).
    let mut windows = Vec::new();
    let mut last = a.clone();
    for _ in 0..10 {
        cx.sleep(Duration::from_secs(2)).await;
        let now = stream.stats();
        windows.push(now.presented - last.presented);
        last = now;
    }
    let (b, seam_b) = (stream.stats(), decibell_core::media::impair::stats().unwrap());
    let requests_b = decibell_core::media::stream_counters::snapshot();
    let secs = 20.0;
    let presented = (b.presented - a.presented) as f64 / secs;
    let received = (b.received - a.received) as f64 / secs;
    let d = |f: fn(&decibell_core::media::impair::ImpairStats) -> u64| f(&seam_b) - f(&seam_a);
    let (media, dropped, reordered, duplicated) = (d(|s| s.media_datagrams), d(|s| s.dropped), d(|s| s.reordered), d(|s| s.duplicated));
    let (fec, nack_filled, delivered, keyframes) = (d(|s| s.fec_frames), d(|s| s.nack_filled), d(|s| s.delivered), d(|s| s.keyframes));
    let nacks_sent = requests_b.nacks_sent - requests_a.nacks_sent;
    let keyframe_requests_sent = requests_b.keyframe_requests_sent - requests_a.keyframe_requests_sent;
    cx.log(format_args!(
        "over {secs} s: the seam saw {media} video datagrams and lost {dropped}, reordered {reordered}, duplicated {duplicated}; \
         FEC rebuilt {fec} frames; NACK filled {nack_filled} fragments; {delivered} frames handed to the decoder ({keyframes} keyframes); \
         received {received:.1} / presented {presented:.1} per s, {} decoder errors, {} keyframe requests from the player, {} dropped by the player; \
         pictures per 2 s: {windows:?}; deltas without their reference since the start: {}; \
         sent to the streamer: {nacks_sent} NACK datagrams, {keyframe_requests_sent} keyframe requests",
        b.errors - a.errors,
        b.keyframe_requests - a.keyframe_requests,
        b.dropped - a.dropped,
        seam_b.missing_reference,
    ));
    ensure!(dropped > 0 && reordered > 0 && duplicated > 0, "the seam must lose, reorder and duplicate");
    ensure!(fec > 0, "FEC rebuilt no frame although {dropped} datagrams were lost");
    ensure!(nacks_sent > 0, "no NACK datagrams sent although {dropped} datagrams were lost");
    ensure!(nack_filled > 0, "no NACKed fragments filled although {nacks_sent} NACK datagrams were sent");
    ensure!(seam_b.missing_reference == 0, "{} deltas reached the decoder without their reference", seam_b.missing_reference);
    ensure!(b.errors == a.errors, "the decoder reported {} errors", b.errors - a.errors);
    ensure!(windows.iter().all(|&n| n > 0), "a 2 s window without a picture: {windows:?}");
    let fps = 60.0;
    ensure!(presented > fps * 0.5, "presented {presented:.1} pictures/s of a {fps} fps stream over the lossy link");

    cx.update(|_, cx| actions::voice::stop_watching_stream(peer_uid, cx))?;
    peer.cue("stop")?;
    if let Ok(line) = peer.wait_line(&cx, "STREAM-STOPPED", Duration::from_secs(15)).await {
        cx.log(format_args!("the streamer: {line}"));
    }
    leave(&cx).await?;
    Ok(())
}
