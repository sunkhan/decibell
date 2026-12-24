# Stream Clipping & Trimmer (Native Client)

Status: design 2026-12-24. Native client (`gpui-client/` + `crates/decibell-core/`) plus
raising the community server's default attachment cap (`src/community/main.cpp`).

## Goals & Owner Decisions (2026-12-24)

Zero-re-encode instant replay clipping for both own outgoing streams and the currently
focused watched stream, with per-speaker voice audio control, privacy opt-out, multi-track
local export, and a modern inline Trimmer & Audio Mixer modal:

1. **Two-stream rolling buffer (zero idle cost)**:
   - When enabled, buffers at most **2 streams simultaneously**:
     - Our **own outgoing stream** (always buffered while streaming).
     - The **currently focused watched stream** (buffered while focused, even if decoding
       is paused while Decibell is unfocused/hidden; cleared when focus moves or unwatching).
   - `0 B` RAM, `0` threads, `0` wakeups when disabled or when no stream is active.
   - Eviction is **GOP-aligned with a 256 MiB per-stream byte cap**: keeps the oldest IDR
     until the next IDR is at least `clip_duration_secs` old (up to 256 MiB). This handles
     both standard 10 s GOP streams (`STREAM_KEYFRAME_SECS = 10`) and 60 s GOP streams
     (`DETAIL_KEYFRAME_SECS = 60`, e.g. Crisp 4:4:4 / Slides) without sawtooth truncation on
     typical desktop content while strictly bounding worst-case RAM.
2. **Server attachment cap**:
   - Raise `DECIBELL_MAX_ATTACHMENT_BYTES` default in `src/community/main.cpp` from 100 MiB
     to **256 MiB** so even untrimmed 60 s 2160p120 clips fit without re-encoding.
3. **Audio tracks & privacy**:
   - **Include voice chat audio** toggle (`clip_include_voice`, default on).
   - **Allow my voice in other people's clips** privacy toggle (`clip_allow_my_voice`,
     default on): carried client-to-client as `FLAG_NO_CLIP` (`0x10`) in the first payload
     byte inside the E2EE MLS / P2P sealed audio datagram. Zero proto/server changes. When
     disabled mid-session, receivers immediately skip new packets and retroactively purge
     that speaker's buffered Opus packets from their rolling clip buffer.
   - **Export track layout for saving to disk** (`clip_export_tracks`):
     - `single` (**default**): 1 audio track (stream audio + selected voice speakers mixed).
     - `dual`: 2 audio tracks (Track 1: Stream audio, Track 2: Voice chat mix).
     - `triple`: 3 audio tracks (Track 1: Combined mix, Track 2: Stream audio only, Track 3: Voice chat only).
   - **Share to chat** always exports a **single mixed track** so inline playback and
     standard players always hear both stream audio and voice chat.
   - **Per-speaker audio removal**: inside the Trimmer modal, each speaker who talked during
     the clip window gets a toggleable avatar chip + speech-activity timeline indicator;
     speakers who opted out via `FLAG_NO_CLIP` are never buffered and shown as opted-out.
4. **Global hotkey & smart target routing (`Action::SaveClip`)**:
   - Bound-keys-only global hotkey (`crates/decibell-core/src/hotkeys/mod.rs`).
   - Target resolution when pressed:
     - **Watched focused stream** if we are *not* streaming, OR if Decibell's window is
       currently focused and a watched stream is focused.
     - **Own stream** if we *are* streaming and Decibell is unfocused/minimized (e.g. playing
       the streamed game) or no watched stream is focused.
   - Always **saves directly to the configured Clips folder** (default: OS Videos/Decibell
     Clips or `<user_data>/clips`) without stealing focus or interrupting gameplay, then
     shows a toast with an **"Edit / Share"** action that opens the Trimmer modal.
   - Retains the clip's separated per-speaker Opus tracks in a small in-memory LRU (last 3
     saved clips, ~2–8 MiB each; video stays on disk in the saved MP4) so opening the
     Trimmer from the toast supports both lossless video trimming and per-speaker audio
     removal without holding duplicate video RAM.

## Architecture Overview

| Layer | Path | Responsibility |
|---|---|---|
| Community server | `src/community/main.cpp` | Raise default `max_attachment_bytes` to 256 MiB |
| Core config | `crates/decibell-core/src/config.rs` | Persist clip settings (`clips_enabled`, `clip_duration_secs`, `clip_include_voice`, `clip_allow_my_voice`, `clip_export_tracks`, `clips_folder`) |
| Core hotkeys | `crates/decibell-core/src/hotkeys/mod.rs` | `Action::SaveClip` press action |
| Core privacy flag | `crates/decibell-core/src/media/pipeline.rs` | `FLAG_NO_CLIP = 0x10` on outgoing voice packets; tap own + peer Opus & stream audio into `clip::recorder()` |
| Core video taps | `crates/decibell-core/src/media/{encoder_thread.rs,encoder_thread_linux.rs,video_recv.rs,audio_stream_pipeline.rs}` | Tap own encoded frames, focused watched reassembled frames (even when decode is paused), and own outgoing stream audio Opus packets |
| Core clip engine | `crates/decibell-core/src/media/clip.rs` | 2-stream GOP-aligned byte-capped ring buffer, per-speaker Opus ring buffer with retroactive `FLAG_NO_CLIP` purge, Opus mixer, `RecentClip` cache (LRU 3), save/trim/re-export orchestration |
| Core MP4 muxer | `crates/decibell-core/src/media/mp4_mux.rs` | Pure-Rust ISO BMFF faststart MP4 muxer + reader for H.264 (`avc1`/`avcC`), HEVC (`hvc1`/`hvcC`), AV1 (`av01`/`av1C`) + 1/2/3 Opus (`Opus`/`dOps`) tracks; lossless GOP-aligned trim reader |
| Core API & events | `crates/decibell-core/src/api/clips.rs`, `events.rs` | Commands to sync settings, set focused stream, trigger save, list/inspect recent clips, trim/export; `CoreEvent::ClipSaved` |
| Model & routing | `gpui-client/crates/decibell-model/` | Clip settings actions, smart hotkey routing (own vs focused stream), recent clip store, toast with "Edit / Share", trimmer open state |
| Settings UI | `gpui-client/crates/decibell-settings/src/tabs/clips.rs`, `keybinds.rs` | Dedicated **Clips** tab (enable, duration, voice inclusion, privacy opt-out, track layout, Clips folder picker) + `Save clip` keybind action |
| Trimmer & HUD UI | `gpui-client/crates/decibell-voice/src/clip_trimmer.rs`, `focus.rs`, `dock.rs` | Modern Trimmer modal (`decibell-media::Player` preview, dual-handle trim timeline, speech-activity tracks, per-speaker audio toggles, Save Over / Save Copy / Share to Chat), focused-stream tracking, manual Clip button |
