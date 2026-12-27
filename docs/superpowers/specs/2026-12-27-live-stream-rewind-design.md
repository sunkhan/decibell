# Live Stream Rewind (Server-DVR Scrubbing)

Status: design 2026-12-27. Spans community server (`src/community/`), shared native core
(`crates/decibell-core/`), and native desktop client (`gpui-client/`). Builds directly on
`2026-12-25-server-side-clipping-design.md` with **zero protobuf wire changes**.

## Goals & Owner Decisions (2026-12-27)

Let viewers of any clippable community voice-channel stream scrub backward up to the server's
configured DVR window (`15/30/45/60 s`), watch recent moments again, pause/resume, and snap
back to the live edge smoothly and fast — while keeping the client **lean, fast, and strictly
MLS end-to-end encrypted**:

1. **Zero idle cost while watching live**:
   - `0 B` extra client RAM, `0%` extra CPU/GPU, `0 B/s` extra network while at the live edge.
   - All rolling buffering stays on the community server's existing zero-knowledge
     `ClipDvrManager` (`RAM` or `Disk` mode).
   - Rewind resources (decoder handoff, audio renderer, bounded 64 MiB compressed segment LRU)
     are allocated **only while rewound** and freed immediately on returning to **LIVE**,
     unfocusing, or leaving the channel.
2. **4 s GOP for high-FPS clippable streams + fast drag preview**:
   - High-FPS streams (`!detail`, including `Crisp 4:4:4` at ≥30 fps) opened while server DVR
     is enabled and `allow_clipping` is ON use a **4 s** periodic IDR cadence
     (`CLIPPABLE_KEYFRAME_SECS = 4`).
   - 5 fps `detail` streams keep **60 s** (`DETAIL_KEYFRAME_SECS = 60`, only 300 frames max)
     to avoid periodic keyframe softening on static slides/text.
   - Non-clippable streams (DVR Off, `allow_clipping = false`, or P2P DM calls) keep their
     existing `10 s` / `60 s` GOPs unchanged.
   - While dragging the scrub handle, the player decodes **keyframe-snapped preview frames**
     immediately; on release, it decodes-and-skips from the preceding IDR to the exact target
     timestamp.
3. **Continuous tailing & edge-nudge on pause**:
   - While playing behind live (e.g. `-20 s`), the client continuously fetches newly sealed
     server segments in the background so playback continues seamlessly without hitting a wall
     at the timestamp where rewind began.
   - If paused and the playhead reaches the oldest trailing edge of the server's rolling buffer
     (`-rewindable_secs`), playback automatically nudges/advances forward along the trailing
     edge so resuming never hits an evicted segment.
4. **Live audio separation & zero-knowledge E2EE**:
   - Rewind fetches **only** `VIDEO_SEALED`, `FEC`, `STREAM_AUDIO_SEALED`, and optional
     `ANNOTATION_SEALED` packets — **never** `AUDIO_SEALED` channel voice packets.
   - While rewound, live `STREAM_AUDIO` from the focused streamer is suppressed locally (with a
     click-free fade) so the viewer hears only the rewound stream audio, while **live voice
     chat** continues uninterrupted.
   - Late joiners cannot decrypt pre-join MLS epochs; the client computes the true decryptable
     rewind depth (`0 s → max_duration_secs`) from its local `ClipEpochArchive` and passes
     `min_epoch` to the server so the scrubber never exposes undecryptable segments.
5. **Save Clip unchanged**:
   - Pressing **Save Clip** (dock button or global hotkey) while rewound continues to freeze a
     clip ending at the **live edge** as today.
6. **Single hardware decoder & zero-flash Live handoff**:
   - Never run two hardware decoders concurrently for the same stream: the live decoder is
     paused while rewound and resumed on return.
   - Both transitions (Live → Rewind and Rewind → Live) keep the current frame on screen until
     the incoming decoder publishes its first picture, eliminating black flashes.
7. **Watched streams only (not own preview) & automatic availability**:
   - Live Rewind is **automatically available** on any community server where clipping DVR is
     enabled (`dvr_mode != Off`) and for any watched stream with clipping enabled
     (`stream.clippable == true`, `uid != me`), up to the server's configured
     `max_duration_secs` (`15/30/45/60 s`). No separate toggle is needed.
   - **Server Settings → Clips** (`gpui-client/crates/decibell-server-settings/src/server/clips.rs`)
     displays a clear note explaining that enabling server clipping also automatically enables
     Live Rewind (up to the configured clip duration) for viewers of clippable streams.
   - The rewind bar is hidden on own stream previews (`uid == me`) to avoid extra GPU decode
     load on a streamer's own machine while capturing/encoding.

---

## Architecture Overview

| Layer | Path | Responsibility |
|---|---|---|
| Server DVR ring | `src/community/clip_dvr.hpp` | Refactor RAM ring into immutable 2 s `std::shared_ptr<const DvrSegment>` blocks (matching Disk mode's 2 s segments) with frame/IDR-aligned sealing, keyframe & epoch index, zero-copy segment reads, and unified `freeze_clip`. |
| Server HTTPS API | `src/community/attachment_http.{hpp,cpp}`, `src/community/main.cpp` | Add read-only `GET /dvr/meta` and `GET /dvr/segment` on existing port 8085 HTTPS/1.1 keep-alive server; verify JWT, membership, active voice channel (`voice_channel_lookup`), `clippable`, and per-user rate/concurrency caps. |
| Encoder GOP | `crates/decibell-core/src/media/{bitrate_preset,encoder,encoder_thread_linux}.rs`, `api/streaming.rs` | Add `CLIPPABLE_KEYFRAME_SECS = 4`; apply to `!detail` streams when server DVR is on and `allow_clipping` is true (including high-FPS `chroma_444`). |
| Core audio & crypto | `crates/decibell-core/src/media/{frame_crypto,pipeline,mod}.rs`, `api/{streaming,voice}.rs` | Expose `earliest_clip_epoch()` + `snapshot_clip_epochs()` for rewind decryption; add lock-free `set_stream_audio_suppressed(Option<i64>)` to silence live `STREAM_AUDIO` for the rewound streamer only. |
| Rewind HTTP client | `gpui-client/crates/decibell-attachments/src/dvr.rs` | Pinned HTTPS/1.1 keep-alive client for `GET /dvr/meta` and `GET /dvr/segment` over existing `Attachments::http` pool. |
| Rewind playback engine | `gpui-client/crates/decibell-voice/src/rewind.rs` | In-memory `.dcdvr` segment parser + `VideoReceiver` (FEC) + MLS decryption → `decibell-video` `Stream::push_timed` (`Timing::admit`) + `decibell-media` `AudioOutput`/`Renderer`; bounded 64 MiB LRU, prefetch, continuous tailing, drag preview, and pause edge-nudge. |
| Focused stream UI | `gpui-client/crates/decibell-voice/src/{focus,players}.rs` | Isolated `RewindBar` GPUI entity inside `FocusView` hover overlay; single-decoder `Viewer` handoff with `Players`; zero-flash Live ↔ Rewind swap; keyboard shortcuts (`Space`, `←`/`→`, `End`). |
| Server Settings UI | `gpui-client/crates/decibell-server-settings/src/server/clips.rs` | Add an informational note in Server Settings → Clips explaining that enabling server clipping automatically enables Live Rewind for clippable streams up to the configured clip duration. |

---

## 1. Community Server: Zero-Copy Segmented DVR

### 1.1 Immutable 2 s `DvrSegment` Architecture (`src/community/clip_dvr.hpp`)

Today, `ClipDvrManager` stores RAM-mode packets in a flat `std::deque<DvrPacket>` and copies
the entire deque under `state_mu_` during `freeze_clip`. If multiple viewers scrub a 60 s
15 Mbps stream concurrently, copying ~110 MB per request under `state_mu_` would cause RAM
spikes and lock contention.

**Refactor `StreamRing` in RAM mode to match Disk mode's segmented model:**

```cpp
struct DvrSegment {
    uint64_t seq = 0;
    int64_t  start_us = 0;
    int64_t  end_us = 0;
    bool     has_keyframe = false;
    int64_t  first_keyframe_us = 0;
    uint32_t min_epoch = UINT32_MAX;   // plaintext u32 LE from VIDEO_SEALED/STREAM_AUDIO_SEALED payload[0..4]
    uint32_t max_epoch = 0;
    int64_t  size_bytes = 0;           // wire_bytes.size() in RAM mode, file size in Disk mode
    // RAM mode: pre-serialized `.dcdvr` record bytes (no 8-byte file magic; raw 19-byte hdr + payload records).
    // Disk mode: empty in memory; read from `disk_path`.
    std::vector<uint8_t> wire_bytes;
    std::string disk_path;
};
```

- **`StreamRing` holds `std::deque<std::shared_ptr<const DvrSegment>> sealed_segments`** plus a
  small mutable `active_seg_buf` (`std::vector<DvrPacket>`, at most ~2 s / ~2–4 MB).
- **Sealing rules** (runs on the existing DVR worker thread; never touches `io_context`):
  - **IDR-aligned seal**: when a `VIDEO_SEALED` packet arrives with `is_keyframe == true` and
    `packet_index == 0` and `active_seg_buf` already spans `>= 1.0 s`, seal `active_seg_buf`
    *immediately before* appending the keyframe. Every periodic IDR then starts at byte 0 of
    its segment — zero wasted pre-IDR bytes on seek.
  - **Ceiling seal**: when `ts_us - active_seg_start_us >= 2.0 s` (`kSegmentDurationUs`), seal
    at the next `frame_id` boundary (so video fragments of one frame stay together in the same
    segment).
  - On sealing in RAM mode, serialize `active_seg_buf` once into a contiguous `wire_bytes`
    buffer wrapped in `std::make_shared<const DvrSegment>` and push to `sealed_segments`.
  - On sealing in Disk mode, write the exact same `.dcdvr` record format to `seg_<seq>.bin`
    and store metadata in `std::shared_ptr<const DvrSegment>` with `disk_path`.
- **Zero-copy reads**:
  - `ClipDvrManager::get_rewind_meta(channel_id, streamer_uid, min_epoch)` locks `state_mu_`
    briefly, walks the ≤35 segment headers, and returns a `DvrMetaSnapshot` (no payload copies,
    no disk I/O).
  - `ClipDvrManager::get_rewind_segment(channel_id, streamer_uid, seq)` locks `state_mu_`:
    - If `seq` matches a sealed segment: copies **one `std::shared_ptr<const DvrSegment>`**
      (O(1), 0 payload bytes copied), releases `state_mu_` immediately.
    - If `seq` matches the in-progress `active_seg_seq`: serializes just `active_seg_buf`
      (<2 s) into a temporary buffer, releases `state_mu_`, and returns it marked
      `sealed = false`.
- **Eviction & `dvr_buffer_cap_mb`**:
  - Pruning drops oldest `std::shared_ptr<const DvrSegment>` entries from the front of
    `sealed_segments` once `end_us < now_us - (max_duration_secs + 6 s)` or when
    `total_ram_bytes_ > cap_bytes`.
  - Any in-flight HTTPS response holding a `shared_ptr` finishes safely even if the segment
    ages out of the ring mid-transfer. (In Disk mode, keep an open `std::ifstream` or copy
    before unlinking, or unlink safely on POSIX / defer unlink on Windows while a reader holds
    a refcount.)
- **`freeze_clip` benefits automatically**:
  - Instead of copying 100 MB of `DvrPacket`s under `state_mu_`, `freeze_clip` grabs the vector
    of `std::shared_ptr<const DvrSegment>`s (plus `active_seg_buf` snapshot) in microseconds and
    releases `state_mu_` before merging with `VoiceRing` and writing the frozen `.dcdvr` file.
- **`VoiceRing` stays strictly separate**:
  - `AUDIO_SEALED` packets live only in `voice_rings_` and are **never** touched by
    `get_rewind_meta` or `get_rewind_segment`.

### 1.2 Plaintext Epoch Extraction (Zero-Knowledge)

To support `min_epoch` filtering for late joiners without touching any keys:
- `VIDEO_SEALED` datagram header is 45 bytes (`VideoPacket` in `src/common/udp_packet.hpp`);
  when `packet_index == 0`, bytes `45..49` are the plaintext `epoch: u32 LE` (from
  `frame_crypto.rs`: `[epoch u32 LE][stream_salt u32 LE][ct][tag]`).
- `STREAM_AUDIO_SEALED` datagram header is 37 bytes (`AudioPacket`); bytes `37..41` are the
  plaintext `epoch: u32 LE`.
- The DVR worker reads those 4 bytes to maintain `min_epoch` / `max_epoch` per segment. No
  ciphertext is ever inspected.

### 1.3 HTTPS/1.1 Endpoints (`src/community/attachment_http.{hpp,cpp}`, `src/community/main.cpp`)

Runs on the existing port 8085 `AttachmentHttpServer` (reusing TLS cert pinning, JWT auth,
and HTTP/1.1 persistent keep-alive connections with fixed `Content-Length` — no chunked
transfer-encoding required).

Wire two non-owning dependencies into `AttachmentHttpServer` from `main.cpp` (same pattern as
`set_authz` and `set_on_clip_published`):
- `set_clip_dvr(chatproj::ClipDvrManager* dvr)`
- `set_voice_channel_lookup(std::function<std::string(int64_t uid)> fn)` — queries
  `SessionManager` on the shared `io_context` thread to return the caller's active voice
  channel ID (empty if not in voice).

#### Endpoint A: `GET /dvr/meta?channel_id=<ch>&streamer_uid=<uid>&min_epoch=<ep>`
- **AuthZ**:
  1. Valid Bearer JWT → `uid_`.
  2. `db_.is_member(uid_)` else `403`.
  3. `voice_channel_lookup_(uid_) == channel_id` else `403` ("Must be in the voice channel").
  4. Stream is actively `clippable` and `dvr_mode != 0` else `404`.
- **Response (`200 OK`, `application/json`, <2 KB)**:
  ```json
  {
    "dvrMaxSecs": 60,
    "serverNowUs": 918273645000,
    "codec": 3,
    "width": 1920,
    "height": 1080,
    "activeSeq": 48,
    "segments": [
      {
        "seq": 31,
        "startUs": 918213000000,
        "endUs": 918215012000,
        "hasKeyframe": true,
        "firstKeyframeUs": 918213000000,
        "minEpoch": 12,
        "maxEpoch": 12,
        "bytes": 2418320,
        "sealed": true
      }
    ]
  }
  ```
  Only segments with `max_epoch >= min_epoch` (when `min_epoch > 0`) are returned. `activeSeq`
  is included as the last entry with `"sealed": false` if it contains at least one packet.

#### Endpoint B: `GET /dvr/segment?channel_id=<ch>&streamer_uid=<uid>&seq=<seq>`
- **AuthZ**: same checks as `/dvr/meta`.
- **Response (`200 OK`, `application/octet-stream`)**:
  - Headers:
    - `Content-Length: <N>`
    - `X-Dvr-Segment-Seq: <seq>`
    - `X-Dvr-Segment-Sealed: 1` (or `0` for active snapshot)
    - `X-Dvr-Start-Us: <start_us>`
    - `X-Dvr-End-Us: <end_us>`
  - Body: 8-byte magic `"DCDVR1\0\0"` followed by raw 19-byte-header `.dcdvr` records
    (`ts_us` in absolute server monotonic microseconds — **not** rebased to 0 — so consecutive
    segments share one continuous timeline without drift!).
  - In RAM mode, `async_write` writes the 8-byte magic + `seg->wire_bytes` directly from the
    immutable `std::shared_ptr<const DvrSegment>` (zero copy).
  - In Disk mode, streams the single 2 s file via the same async chunked-file-read pump used by
    `handle_get`.
  - Returns `410 Gone` if `seq` has already aged out of the ring, or `404 Not Found` if the
    stream ended / DVR was turned off.

#### Rate Limiting & Egress Protection
- Per-user token buckets inside `AttachmentHttpServer`:
  - `/dvr/meta`: burst 8, refill 4/s (`429 Too Many Requests` with `Retry-After: 1`).
  - `/dvr/segment`: burst 24, refill 12/s.
- Max **2 concurrent in-flight `/dvr/segment` transfers per `uid`** (prevents parallel
  download spam from saturating server egress).

---

## 2. Encoder Keyframe Cadence (`crates/decibell-core/src/media/`)

In `crates/decibell-core/src/media/bitrate_preset.rs`:
- Keep `STREAM_KEYFRAME_SECS: u32 = 10` and `DETAIL_KEYFRAME_SECS: u32 = 60`.
- Add `pub const CLIPPABLE_KEYFRAME_SECS: u32 = 4;`.

Apply uniformly in both Windows (`encoder.rs` `HwEncoder::open` and `SwEncoder::open`) and
Linux (`encoder_thread_linux.rs`):

| Stream mode | `clippable_gop` | Periodic IDR interval | Rationale |
|---|---|---|---|
| `detail` (5 fps) | any | `60 s` (`DETAIL_KEYFRAME_SECS`) | 5 fps × 60 s = 300 frames max; avoids pulsing static slides/docs. |
| `!detail` (incl. `Crisp 4:4:4` ≥30 fps) | `true` | **`4 s`** (`CLIPPABLE_KEYFRAME_SECS`) | Max 4 s (~240 frames @ 60 fps) decode-and-skip on exact seek (~150–300 ms on GPU); aligns cleanly with 2 s DVR segments. |
| `!detail`, `chroma_444` | `false` | `60 s` (`DETAIL_KEYFRAME_SECS`) | Existing behavior when DVR is off / clipping disallowed / P2P call. |
| `!detail`, 4:2:0 | `false` | `10 s` (`STREAM_KEYFRAME_SECS`) | Existing behavior. |

`clippable_gop` is passed into `StartStreamArgs` / encoder config from the client when
`allow_clipping == true` and the target community's `CommunityClipConfig.dvr_mode != 0` (no
wire change needed).

---

## 3. Shared Core Additions (`crates/decibell-core/`)

Minimal, lock-free additions to `decibell-core`:

1. **MLS epoch helpers (`media/frame_crypto.rs`)**:
   - `pub fn earliest_clip_epoch() -> Option<(u32, Instant)>` — returns the oldest
     `(epoch, recorded_at)` currently in `ClipEpochArchive` (which already keeps up to 64
     epochs over the last 120 s).
   - Existing `snapshot_clip_epochs() -> Vec<(u32, [u8; 32])>` is reused directly (and re-read
     whenever a packet arrives with a newer epoch than cached, handling live MLS rotations
     seamlessly while tailing!).
2. **Per-streamer live `STREAM_AUDIO` suppression (`media/mod.rs`, `media/pipeline.rs`, `api/voice.rs`)**:
   - Add `static SUPPRESSED_STREAM_AUDIO_UID: AtomicI64 = AtomicI64::new(0);` (0 = none) with
     `api::voice::set_stream_audio_suppressed(streamer_uid: Option<i64>)`.
   - Checked in `pipeline.rs` (`on_voice_datagram_at`) right beside the `WATCHED_STREAMS`
     check: when `is_stream && sender_uid == suppressed`, drop the incoming `STREAM_AUDIO`
     datagram so the live stream audio mixer ramps smoothly to silence via its existing
     tail/concealment path while **live voice chat (`AUDIO_SEALED`) and all other streams
     continue untouched**.
   - Automatically cleared to `0` on voice channel leave / disconnect / stop watching.
3. **Reusable `.dcdvr` packet decoder helper (`media/clip.rs` or `media/dvr_decode.rs`)**:
   - Extract the packet-level `.dcdvr` parsing + `VideoReceiver` + MLS decryption loop out of
     `import_server_dvr_clip` into a stateful streaming struct `DvrStreamDecoder`:
     - Accepts raw segment bytes (`push_segment_bytes(bytes, &epoch_map)`),
     - Emits `DecodedDvrVideoFrame { pts_us, is_keyframe, codec, data: Arc<[u8]>, description: Option<Arc<[u8]>> }`,
     - Emits `DecodedDvrAudioPacket { pts_us, seq, stereo, talkspurt_break, opus: Vec<u8> }`,
     - Maintains one `VideoReceiver` across consecutive sequential segments (so any frame whose
       fragments straddle a segment boundary reassembles cleanly) and resets `VideoReceiver` on
       non-contiguous seeks.

---

## 4. Client Rewind Engine (`gpui-client/`)

### 4.1 HTTP Transport (`gpui-client/crates/decibell-attachments/src/dvr.rs`)

Add two methods on `Attachments` reusing the existing pinned TLS HTTP/1.1 keep-alive pool
(`self.http`):
- `fetch_dvr_meta(server_id, channel_id, streamer_uid, min_epoch) -> Result<DvrMeta, Error>`
- `fetch_dvr_segment(server_id, channel_id, streamer_uid, seq) -> Result<DvrSegmentPayload, Error>`

Cancellation-friendly: dropping the Tokio future cancels in-flight segment fetches cleanly when
the user scrubs elsewhere or clicks **LIVE**.

### 4.2 Ephemeral Rewind Player (`gpui-client/crates/decibell-voice/src/rewind.rs`)

A lightweight controller created **only when the user leaves Live** (scrubs back, presses `←`,
or presses `Space` to pause) and **dropped completely** on returning to Live or unfocusing:

- **Video pipeline**:
  - Registers a dedicated timed stream in `VideoHub` with key `format!("rewind:{uid}")`,
    `set_timing(Some(rewind_timing))`, and `set_reorder(false)` (all Decibell streams encode
    with `max_b_frames = 0`, so zero reorder delay!).
  - Uses the exact same GPU hardware decoders (Vulkan Video / D3D11VA / NVDEC / VA-API) and
    `VideoView` surface presenter as live streams.
- **Audio pipeline & master clock**:
  - Opens a `decibell-media::output::Device` targeting the user's configured stream-audio
    output device (separate stream device if enabled, else voice output device — identical to
    `decibell-media::Player`) paired with `decibell-media::render::Renderer`.
  - Decodes `DecodedDvrAudioPacket` via `OpusDecoder` / `StereoOpusDecoder` (48 kHz) into the
    audio ring, respecting the user's stream volume (`settings.stream_volume`) and mute state.
  - The audio renderer's media clock drives `Timing::admit(epoch, pts_us)` (falling back to a
    monotonic wall clock when `stream.has_audio == false` or audio output is unavailable).
- **Bounded Ephemeral Segment Cache**:
  - Stores fetched segments (`seq → Arc<DecodedSegment>`) in an LRU capped at **64 MiB**
    (compressed encoded video frames + Opus packets — typically holds 30–60 s of 1080p60).
  - Evicts furthest-from-playhead segments first when over 64 MiB.
  - Freed completely when `RewindSession` drops (`0 B` retained at Live).
- **Seek & Drag Fast Path**:
  1. **While dragging the scrubber**:
     - Debounce fetch requests (~50 ms) and cancel any superseded in-flight fetch.
     - Locate the nearest segment with `has_keyframe == true` and `first_keyframe_us <= target_us`
       from the cached `DvrMeta`.
     - If already in the 64 MiB LRU → feed **only that single IDR frame** with a bumped `epoch`
       into `Stream::push_timed` (instant preview, `<16 ms`, `0` skipped P-frames, audio muted
       while dragging).
     - If not cached → fetch just that **one 2 s segment** (~2–4 MB, ~50–150 ms), cache it, and
       render its IDR immediately.
  2. **On drag release (or `←`/`→` jump)**:
     - If `target_offset_from_live <= 750 ms` → snap straight back to **LIVE**.
     - Otherwise bump `epoch`, start feeding from the preceding IDR with `Admit::Skip` for
       frames `< target_us` and `Admit::Show` from `target_us` onward (with 4 s GOP, at most
       ~150–300 ms on GPU), fade audio in at `target_us`, and resume playback.
- **Continuous Tailing Loop**:
  - Keeps 2 segments prefetched ahead of the playhead (~4 s lookahead).
  - Refreshes `/dvr/meta` every 2 s while rewound to discover newly sealed segments and updated
    `serverNowUs` + `earliestUs`.
  - Refreshes `snapshot_clip_epochs()` automatically if an incoming segment has
    `max_epoch > known_max_epoch`.
  - **Pause edge-nudge**: while paused, if `playhead_us < earliest_available_us + 1_000_000`
    (within 1 s of falling off the rolling buffer edge), smoothly advance `playhead_us` along
    `earliest_available_us + 2_000_000` (displaying the newest edge IDR) or auto-resume at the
    edge, showing a brief subtle indicator on the timecode pill so the viewer knows the buffer
    window moved.

### 4.3 Single-Decoder Handoff & Zero-Flash Transitions (`focus.rs`, `players.rs`)

Because consumer GPUs have finite hardware decode sessions (NVDEC / VCN / QSV), **at most one
decoder** runs for the focused stream at any time:

- **Live → Rewind**:
  1. `set_stream_audio_suppressed(Some(uid))`.
  2. Spawn `RewindSession` on `VideoHub` key `rewind:{uid}` and hold its `Viewer`.
  3. Keep painting the live `Viewer` until `rewind:{uid}` emits its first `StreamEvent::Picture`
     (typically 50–150 ms).
  4. Atomically swap `FocusView` to paint the rewind `Viewer`, and tell `Players` to release
     the live `Viewer` for `uid` (which triggers `HubCallbacks::interest(uid, false)` →
     `set_stream_frame_sink(false)`, pausing live decode and saving CPU/GPU/decrypt work while
     keeping `WATCH_STREAM_REQ` active on the server so the stream stays watched).
- **Rewind → Live**:
  1. Re-acquire the live `Viewer` for `uid` (`Players` + `FocusView`), which immediately sends
     an unthrottled `KEYFRAME_REQUEST` (`set_stream_frame_sink(true)` already does this in
     `crates/decibell-core/src/api/streaming.rs#L1004-L1014`).
  2. Keep painting the last rewound picture (still held by the rewind `Viewer`) until the live
     stream publishes its first new picture (~1 RTT, 50–150 ms) — **zero black flash**.
  3. Atomically swap `FocusView` back to the live `Viewer`, call
     `set_stream_audio_suppressed(None)`, and drop `RewindSession` + its `VideoHub::remove`
     entry (freeing the decoder, GPU textures, audio stream, and 64 MiB cache immediately).

### 4.4 Interactions & Edge Cases

- **Unfocusing to grid / switching focused stream / leaving voice / stream ends**: immediately
  tear down `RewindSession`, clear `set_stream_audio_suppressed(None)`, and remove `rewind:{uid}`
  from `VideoHub`.
- **Zoom & Pan (`StreamZoom`)**: works identically on the rewound `VideoView` because `FocusView`
  just passes the active `&Viewer` into `self.zoom.video_element(...)`.
- **Remote Takeover & Live Annotations**:
  - While rewound, live annotation drawing and remote takeover engagement are disabled (you
    cannot click/draw onto past frames). Engaging Remote Takeover or Annotation Draw mode
    auto-snaps back to **LIVE** first.
  - (Optional follow-up: render recorded `ANNOTATION_SEALED` strokes synchronized to the
    rewound playhead using existing `AnnotationTimeline`.)
- **Server DVR turned Off mid-rewind / stream loses `clippable` / `404` / `410`**: gracefully
  snap back to **LIVE** and hide the rewind bar.
- **Late joiner**: `available_rewind_secs = min(server_max_duration_secs, elapsed_since_earliest_epoch_or_stream_start)`.
  The scrub bar renders smoothly from `0 s` up to `max_duration_secs` (hidden until `>= 2 s` of
  decryptable history exists).

---

## 5. UI / UX in `FocusView` (`gpui-client/crates/decibell-voice/src/focus.rs`)

- **Placement & Auto-Hide**:
  - Rendered inside `FocusView`'s bottom overlay above `VoicePane`'s 80 px bottom utility dock
    (`bottom_inset`), in both standard focused mode and fullscreen.
  - Fades in/out with the existing `OVERLAY_HIDE` (2.5 s) pointer-inactivity timer; stays
    visible while the pointer hovers the bar, while dragging, or while paused.
- **Performance Isolation**:
  - Implemented as an isolated GPUI `Entity<RewindBar>` (same pattern as `PlayheadNeedle` /
    `PlayheadTimecode` in `clip_trimmer.rs`) so 15–30 Hz playhead updates while rewound only
    repaint the slim scrubber bar — **never** `FocusView` or the video stage.
  - While at Live and the overlay is hidden, `RewindBar` runs **0 timers** and triggers **0
    repaints**.
- **Controls**:
  - **Play / Pause** icon button.
  - **Scrub track**: slim rounded bar spanning `-<available>s` to `LIVE`, with subtle cached
    segment tint, hover timecode tooltip (`-14.2s`), and smooth circular drag thumb.
  - **LIVE pill**:
    - At Live: red indicator dot + `"LIVE"`.
    - Behind Live: muted dot + `"-14s · LIVE"` clickable pill (one click snaps back to Live).
- **Keyboard Shortcuts** (when `FocusView` has focus and neither Takeover nor Annotation text
  input is active):
  - `Space`: Pause / Resume (pressing `Space` at Live pauses right at `-0s`, entering rewind).
  - `←` / `→`: Seek `-5 s` / `+5 s` (clamped to rewindable range; `→` past `-0.75 s` snaps to Live).
  - `End`: Snap immediately to **LIVE**.
  - Note: outside fullscreen, `Space` currently exits focus to grid (per `focus.rs` doc comment)
    — when a rewind bar is present, keep `Esc` / click-on-video for returning to the grid and
    bind `Space` to play/pause, matching media-player muscle memory.

---

## 6. Verification Plan

1. **Community server C++ unit tests (`src/community/tests/`)**:
   - `ClipDvrManager` RAM & Disk segment sealing on IDR and 2 s boundaries.
   - Zero-copy `get_rewind_segment` + `min_epoch` filtering in `get_rewind_meta`.
   - Strict exclusion of `VoiceRing` (`AUDIO_SEALED`) from rewind endpoints.
   - `freeze_clip` parity after the `DvrSegment` refactor (including opt-out voice purge).
   - Rate-limit & concurrency-cap enforcement and non-member / wrong-voice-channel `403` checks.
2. **Core Rust unit tests (`crates/decibell-core/`)**:
   - GOP interval matrix across `detail`, `chroma_444`, and `clippable_gop` (Windows & Linux).
   - `DvrStreamDecoder` multi-segment frame reassembly + MLS epoch rotation mid-rewind.
   - `earliest_clip_epoch()` and `set_stream_audio_suppressed()` (verifying live voice chat
     passes through untouched while target `STREAM_AUDIO` is dropped).
3. **GPUI client tests & manual profiling (`gpui-client/`)**:
   - LRU cap enforcement (≤ 64 MiB while rewound, 0 B after returning to Live).
   - Single active decoder verification during Live → Rewind → Live handoff (no black flash).
   - Pause at `-max_duration_secs` edge-nudge behavior.
   - Late-joiner rewindable window ramp-up (`0 s → max_duration_secs`) with zero undecryptable
     frame errors.
