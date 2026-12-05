# Audit 2, part D: §8 Screen sharing and §9 App, settings and shell

Auditor D, 2026-12-03. Tree: `gpui-client` at `7c2ed173` (its code is `52052311`'s: the two commits since change
`HANDOFF.md` only). Self-tests ran against the frozen build `.worktrees/land/gpui-client/target-nolto/release/decibell`
through `tools/selftest.sh --bin`, one window at a time, shared with three other auditors, with the owner at the
desktop. Nothing was fixed or built. Every claim about code cites `file:line` (paths from the repository root
unless they start with a crate name, which means `gpui-client/crates/<crate>/`).

## Summary

**26 findings.** By kind: 11 `bug`, 8 `untested`, 3 `missing`, 1 `differs`, 3 `question`. By severity: S1 0, S2 4,
S3 11, S4 11.

| | S1 | S2 | S3 | S4 |
|---|---|---|---|---|
| bug | 0 | 4 (D-8, D-15, D-21, D-25) | 3 (D-2, D-10, D-18) | 4 (D-4, D-9, D-11, D-23) |
| untested | 0 | 0 | 7 (D-3, D-5, D-12, D-16, D-17, D-19, D-22) | 1 (D-1) |
| missing | 0 | 0 | 0 | 3 (D-7, D-20, D-24) |
| differs | 0 | 0 | 0 | 1 (D-6) |
| question | 0 | 0 | 1 (D-13) | 2 (D-14, D-26) |

**The ten that matter most**
1. **D-15** (8.10, S2): stream ducking runs one envelope stepped per decoded frame of *every* watched stream: with
   two watched streams that have sound, the gain jumps at each frame boundary (clicks) and hold / release run twice
   as fast.
2. **D-25** (`e2fd1b3a`, S2): the 24 MiB shared image cache evicts images drawn in the same frame once the screen
   needs more than it holds (server pictures are decoded at 880 × 302, posters at 960 px), and then re-decodes and
   redraws in a loop at rest, with flicker.
3. **D-8** (8.8, S2): a video frame sealed under an epoch the viewer doesn't hold yet is dropped with no keyframe
   request; the picture smears until the 10 s keyframe. MLS self-updates (`2e4afc77`) make epoch changes routine.
4. **D-21** (9.15, S2): toasts sit above every layer, 158 px from the top, and cover dialogs' and settings windows'
   upper controls for 5–20 s (confirmed: "New sign-in" over Account's Change password; "Encryption unlocked" over
   Go Live's ✕); a first click only closes the toast.
5. **D-2** (8.2, S3): the zero-copy NVENC path's error return leaves FFmpeg pointing into a capture buffer the pool
   may free (read-after-free risk).
6. **D-10** (8.9, S3): a late or duplicated keyframe fragment after FEC completed its frame starts a phantom assembly
   that sends NACKs and two spurious keyframe requests.
7. **D-18** (9.5, S3): in Studio Mode the dimmed processing switches stay live, and the automatic-sensitivity switch
   changes the saved setting while it keeps showing off.
8. **D-13** (8.9, S3): pacing now runs at every frame rate on the encoder thread (up to 40 % of each interval asleep,
   capture queue of one): 1440p120 / 4K120 need measuring again.
9. **D-5** (8.4, S3): nothing tests the new right-click stream menu, the fullscreen bar's controls or the focused
   volume.
10. **D-12 / D-16 / D-19** (S3): the native-only transport, ducking and most of the new Settings → Audio controls have
   no self-test; the audio ones also need the owner's listening test (CLAUDE.md's audio rule).

**Self-tests run today** (frozen build of `52052311`; logs under `~/.cache/decibell-dev/scratch/audit2-d/`). The
session was **locked from about 15:40 to 16:03** (`loginctl show-session 2 -p LockedHint` read `yes`): every test
that needed a frame then failed waiting for something on screen or counted 0 frames. Those batches were stopped
(only my own PIDs) and rerun after the unlock; the reruns are the results below.
- **§8, all PASS**: `voice-stream-gate`, `voice-golive-sources`, `voice-golive-dialog`, `voice-golive-software`,
  `encoder-software`, `voice-stream-sound`, `voice-stream-audio`, `voice-two-streams`, `voice-focus-view`,
  `voice-watch`, `voice-watch-hidden`; after the unlock `voice-stall`, `call-share`, `voice-mini-player`,
  `voice-log-out-stream`.
- **§9, all PASS**: `kit-toast`; after the unlock `themes`, `settings-appearance-apply`, `settings-new-sign-in-toast`,
  `settings-rename`, `settings-rename-refusals`, `settings-password-wrong`, `settings-log-out`, `avatar-editor`,
  `settings-password`, `shell-signout`, `settings-devices-signout`, `settings-devices-sign-out-all`, `regional`,
  `settings-privacy-dms`, `settings-crash-banner`, `settings-e2ee`, `settings-audio-meter`, `settings-audio-in-voice`,
  `settings-audio-in-call`, `voice-audio-tab`, `settings-keybinds-record`, `settings-keybind-mouse-guide`,
  `keybind-labels-layout`, `hotkeys-focused`, `settings-network-caps`, `settings-network-leave`, `settings-codecs`,
  `settings-close-ways`, `server-settings-narrow`, `server-settings-leave-shake`, `window-state`, `settings-open`,
  `settings-idle`, `kit-modal`, `servers-join-link`, `deep-link-arg`, `single-instance`, `attention`, `call-ring`,
  `taskbar-progress`, `content-embed`, `gif-picker`, `dm-e2ee-keys`, `idle-x11`, `session-lock-away`,
  `content-download`.
- **Failed only while locked, passed on the rerun**: `voice-stall`, `call-share`, `voice-mini-player`, `themes` (twice:
  "switching to pure-black-oled drew 0 and presented 0 frames"), `settings-appearance-apply`,
  `settings-new-sign-in-toast`, `settings-rename`, `content-embed`, `gif-picker`. `people-voice-nickname` (2.x, not
  this part's) failed while locked and was not rerun.
- **`packaging/tests/release_e2e.py`** (under the lock): **24 passed, 0 failed** (11 updater, 3 apply, 10 crash).
- Not run: the core's and the client's unit tests (they need a build). Where a row's evidence is a unit test, it was
  read, not run.

How the rows were read: every row's rules against the code; deepest in the owner's commits (`a1ee793e` whole,
`e2fd1b3a`'s streaming and memory parts, `2e4afc77`'s ducker, `844df37e` whole, `d20ecf33` / `18ec7a53`'s stream
menu, focus view and audio tab). For the §9 rows the owner did not change (9.2, 9.4, 9.6–9.10, 9.12, 9.13) the
evidence is the self-tests' descriptions and today's passes, with assertions read for `attention`, `settings-codecs`,
`kit-toast`, `themes` and the tests' toast workarounds.

**Rows after this audit** (`PARITY.md`): 10 `done` (8.5, 9.2, 9.4, 9.6, 9.7, 9.8, 9.9, 9.10, 9.12, 9.13), 4 `needs
owner` (8.3, 8.7, 9.11, 9.14), 11 `partial` (8.1, 8.2, 8.4, 8.6, 8.8, 8.9, 8.10, 9.1, 9.3, 9.5, 9.15).

**Could not be checked here**: anything on NVENC capture (no self-test streams through it; no real portal pick), the
loss-recovery behaviour on a lossy link (no `tc netem` without root), the audio findings by ear, Windows, the four
themes by eye, a real Sentry receipt or update.

## §8 Screen sharing (streams)

### 8.1 Go Live

Holds: the presets (`decibell-model/src/live/voice/go_live.rs:295-330`), Advanced's 5 / 15 / 30 / 60 / 120 fps
(`decibell-voice/src/go_live.rs:1415`), the panel beside the dialog from 880 / 1184 px (`go_live.rs:364-365`), the
STREAM gate and the source grid all match the row; `voice-stream-gate`, `voice-golive-sources`, `voice-golive-dialog`
and `voice-golive-software` passed. A real portal pick and NVENC need the owner.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-1 | untested | S4 | The options panel beside the dialog (wide windows) against the stacked layout (narrow) has no self-test: `voice-golive-dialog` switches presets and Advanced's resolution at one window size. | `decibell-voice/src/go_live.rs:364-376,457-508`; the test's description in `--selftest list` | S **Fixed: Self-tests: Go Live's options panel beside the dialog in a wide window, stacked in a narrow one, nothing clipped at 800 × 600 (audit 2, D-1)** (`voice-golive-layout`, `voice-golive-layout-grid`) |
| (D-21) | | | The "Encryption unlocked" toast lies over the dialog's ✕ (see 9.15). | `decibell-voice/src/selftests.rs:2933-2938` | |

### 8.2 Capture + encode

The software path is proven here (`encoder-software`, `voice-golive-software` passed: the fake portal's test pattern
into SVT-AV1, decoded by the peer). Everything the owner's `e2fd1b3a` changed on the Linux NVENC path is not run by
any self-test (every Go Live self-test forces `DECIBELL_ENCODER=software`), and one of its error paths is unsafe.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-2 | bug | S3 | The zero-copy NVENC path hands FFmpeg the caller's capture buffer wrapped in a no-op `AVBufferRef`. If FFmpeg still holds a reference after draining (`remaining_refs != 1`, e.g. NVENC had no free input surface, now that `e2fd1b3a` cut the surfaces to 2 at ≤ 1080p60), the function drops its own guard and returns `Err`, but FFmpeg keeps the pointer; the encoder thread carries on with the same encoder for up to `MAX_CONSECUTIVE_FAILURES` frames, and the capture pool frees buffers it can't keep (an undersized one at a resolution change, any above 4K, or the third when two are pooled). A later `avcodec_send_frame` / receive can then read freed memory. Not reproduced (no NVENC self-test); found by reading. | `crates/decibell-core/src/media/encoder_linux.rs:1170-1233`; `encoder_thread_linux.rs:548-583`; `capture.rs:111-116,217-234` | S **Fixed: core: NVENC holds a reference to the capture buffer it reads; pool captures of any size (audit 2 D-2, D-4)** (the AVBuffer's free holds a reference to the capture buffer; tested on this machine's NVENC) |
| D-3 | untested | S3 | `e2fd1b3a`'s Linux streaming changes (borrowed `AVFrame` into NVENC, 2 / 3 NVENC surfaces, 2-slot `RawFramePool`, depth-1 capture queue, clamped PipeWire SHM slots, cached probe at voice join) have no self-test on this machine's NVENC; the unit test that needs NVENC (`encoder_linux.rs:1565`) was not run (no builds in this audit). **Owner**: Go Live through the KDE portal at 1080p60, 1440p120 and 4K60 with NVENC, a resolution change of the shared window mid-stream, and a stream after the GPU's NVENC sessions are taken by another app (the cached probe says yes). | `crates/decibell-core/src/media/capture_pipewire.rs:73`, `encoder_linux.rs:866-892`; `decibell-voice/src/selftests.rs` (every Go Live test sets `DECIBELL_ENCODER=software`) | M **Fixed: Streams over a lossy link and through NVENC in self-tests; the share's counters (audit 2 D-12, D-3)**, except a resize of the source mid-stream (`voice-golive-nvenc`: NVENC through the real capture path, 60 of 60 frames sent of 60 captured, no encode error; GStreamer's `pipewiresink` can't renegotiate once connected, so no test source here can resize: the owner's check in PARITY 8.2; the encoder's side of a size change is the core's NVENC unit test) |
| D-4 | bug | S4 | A capture larger than 4K UHD (5K, 8K) is not pooled: every frame's buffer is allocated and freed (`MAX_POOLED_BYTES`), and with `M_MMAP_THRESHOLD` pinned at 128 KiB (D-26) each is a fresh `mmap` that page-faults its 59+ MB on the capture thread, every frame. | `crates/decibell-core/src/media/capture.rs:61-65,217-219`; `decibell-app/src/main.rs:10-30` | S **Fixed: core: NVENC holds a reference to the capture buffer it reads; pool captures of any size (audit 2 D-2, D-4)** (pool bounded by count only: at rest at most 2 × 59 MB at 5K, 2 × 133 MB at 8K, while the capture runs) |

### 8.3 Stream audio

Holds on Linux: `voice-stream-sound` (the picker, Only these / All except / All apps live, never Decibell's own
nodes) and `voice-stream-audio` (heard only while watched, the volume, the separate output, server-muted keeps its
sound) passed. Two machines by ear and Windows' WASAPI mixer remain the owner's.

### 8.4 Watching

The grid, focus, overlays, fullscreen and Stop watching (dock) work and are tested (`voice-two-streams`,
`voice-focus-view`, `voice-watch`, `voice-watch-hidden`, `voice-stall`, `call-share`: all passed today; `voice-stall` and
`call-share` on their second run, the first having failed while the desktop was locked). The owner's new
controls (`d20ecf33`, `18ec7a53`) are not.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-5 | untested | S3 | No self-test opens the right-click stream menu (on a watched tile, a focused stream, a call's) or uses any of its rows (Mute / Unmute stream, volume and Reset, Duck when others speak and its amount, Stop watching), and none presses the fullscreen bar's mute, deafen, volume, Stop watching or Exit, or the focused view's bottom-right volume: no probe of `stream-menu:*`, `fs-*` or `focus-volume` is used by any test. | `decibell-voice/src/menus.rs:764-976`, `focus.rs:709-807`; `grep 'stream-menu\|fs-\|focus-volume' decibell-voice/src/selftests.rs` finds only `dock-stop-watching` | M **Fixed: Self-tests: the stream menu, the fullscreen bar and a call's stream menu, by clicks and by keys (audit 2, D-5 / A-12, D-7)** (`voice-stream-menu`, `voice-fullscreen-bar`, `call-stream-menu`: every row and button, read as the gain handed to the core and the tone's level on the null sink; the ducking row and slider in the engine's log) |
| D-6 | differs | S4 | The fullscreen bar shows the "You're muted" bubble whenever `muted_speaking`; the user panel hides it where we have no SPEAK (unmuting would not let us talk). Same state, two answers. | `decibell-voice/src/focus.rs:762-764` against `decibell-shell/src/user_panel.rs:294-297` | S | **Fixed (owner decision a4):** shared `decibell_shell::speak_blocked` and `shows_muted_bubble` used by both; `voice-fullscreen-bubble` step 1 updated.
| D-7 | missing | S4 | The stream menu has no keyboard way in (only `MouseButton::Right` handlers; no context-menu key / Shift+F10) and its rows are plain `div`s with `on_click`, not tab stops. Electron had no such menu, so this is a gap of the new feature, not a parity regression. | `decibell-voice/src/tiles.rs:624-629`, `focus.rs:614-617`, `calls.rs:810-813`, `menus.rs:794-960` | S **Fixed: The stream menu from the keyboard: the context-menu key or Shift+F10 on a watched tile or the focused stream, worked as the kit's menus (audit 2, D-7)** (the focused stream's video, the voice view's and a call's, is a tab stop outside fullscreen; in the menu the first control takes focus, ↑ / ↓ / Home / End move over the rows and both sliders, Enter / Space press, Escape gives the focus back; self-test `voice-stream-menu-keys`, kit unit tests) |

### 8.5 Mini-player

Holds: `voice-mini-player` (dragged to the top-left corner and saved, widened by its grip and saved, × stops watching)
and `voice-watch` (the mini-player shows once the voice view is left, at the stream's rate; a press returns and the
focused stream grows out of it) passed today (the mini-player test on its second run, the first having failed while
the desktop was locked). Not changed by the owner's commits (`git log -- decibell-voice/src/mini.rs`).

### 8.6 Thumbnails

Holds as far as one machine shows: perf4's poster is drawn on its unwatched tile (`voice-two-streams`
passed today). Since `e2fd1b3a` posters go through the shared 24 MiB image cache (`decibell-voice/src/tiles.rs:391`),
and a full channel's posters can fill it: see D-25. Thumbnails of a real capture seen from another client are the
owner's.

### 8.7 Take stream with me

Holds: `voice-golive-software` carries a live stream from Lounge into Squad with the option on and ends it with the
option off (passed). `VideoSender::retarget` keeps the frame ids and swaps socket and key ring in one store
(`crates/decibell-core/src/media/video_pipeline.rs:195-201`); the force-keyframe slot follows the swap
(`mod.rs:1779-1789`). A real capture carried across channels is the owner's.

### 8.8 Encryption

Video is sealed per frame before chunking and FEC (`video_pipeline.rs:240-258`), so FEC and NACK see only
ciphertext and the relay only headers; `voice-watch` and `voice-golive-software` (MLS channels) passed. One
consequence of how a frame that doesn't open is handled matters more now that epochs change every few minutes.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-8 | bug | S2 | A reassembled frame that doesn't open (sealed under an epoch the viewer doesn't hold yet: the streamer merged a commit before the viewer did, as the committer does on `COMMIT_RES` while others wait for the broadcast) is dropped **after** the receiver advanced its delivery cursor, with no keyframe request and no discontinuity flag. The deltas after it go to the decoder against a reference it never got: a smeared picture until the periodic keyframe, which is 10 s away. Epoch changes were joins and leaves; since `2e4afc77` every member also self-updates every 15–17 min, so in a channel of N members this happens about every 16 / N minutes per watched stream if the race is lost. Not reproduced (needs a commit during a watched stream; no self-test does that); found by reading. | `crates/decibell-core/src/media/video_recv.rs:153-168` (open fails → `return`, `discontinuity: false` at `:178`); `frame_crypto.rs:330-342` (no future epoch); `e2ee/group.rs:12-13,54-60,540-548`; `bitrate_preset.rs:55` | S **Fixed: core: a frame that doesn't open is lost; keyframe fragments after completion and early parity (audit 2 D-8, D-10, D-11)** (a frame that doesn't open is lost: the chain waits for a keyframe, one is asked for at once, the next delivered frame is flagged as after a loss; tested with real sealing) |
| D-9 | bug | S4 | Sealing allocates and copies the whole frame twice per sent frame (`cipher.encrypt` returns a new `Vec`, then `out` copies it with the 8-byte header), against "no per-frame allocation or copy on hot paths"; the receive side already decrypts in place (`open_video_frame_buf`). Predates the owner's commits. | `crates/decibell-core/src/media/frame_crypto.rs:489-509`, called per frame at `video_pipeline.rs:242` | S **Fixed: core: seal a video frame in place into the sender's own buffer (audit 2 D-9)** (byte-identical to the old routine, no allocation in a steady sealed stream) |

### 8.9 Loss recovery (native only, `a1ee793e`)

The sender is sound: one XOR parity per group of ≤ 5 chunks including the frame's short last group
(`video_pipeline.rs:298-346`), parity over the sealed bytes (so recovery reproduces ciphertext the AEAD then checks),
no allocation per packet (`wire_bytes`), bursts spread over 40 % of the interval with a hard deadline
(`video_pipeline.rs:76-104,279-291`; 120 fps widens bursts to keep gaps ≥ 450 µs). The relay forwards FEC
(`src/community/main.cpp:7658-7716`). The receiver recovers one loss per group in any order of data and parity,
ignores a duplicate parity, bounds parity groups per frame (`MAX_FEC_GROUPS`), frames per sender (64) and senders (8).
What is wrong is at the edges, and nothing runs it end to end.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-10 | bug | S3 | A **keyframe** fragment that arrives after its frame completed (the "lost" original arriving late once FEC rebuilt it, which FEC makes possible, or a network duplicate) is not skipped (only deltas behind the cursor are), so it opens a new assembly that can never complete: it is NACKed (all its other indices, 64 per packet) every 40–50 ms, after two NACK rounds raises a keyframe request (~125 ms), and when it goes stale at 500 ms raises another, as `cleanup_stale` treats any stale keyframe assembly as a lost keyframe. Each spurious keyframe is itself a large paced burst. It also holds a pooled buffer the size of the keyframe for 500 ms. | `crates/decibell-core/src/media/video_receiver.rs:652-656` (`!is_keyframe &&`), `:678-689`, `:778-800` (retries → `want_pli`), `:862-878`; `prune_obsolete_assemblies` skips keyframes (`:501-509`) | S **Fixed: core: a frame that doesn't open is lost; keyframe fragments after completion and early parity (audit 2 D-8, D-10, D-11)** |
| D-11 | bug | S4 | A parity packet that arrives before any fragment of its frame is dropped (no assembly to attach it to), so a reordering that puts the first group's parity ahead of its data loses that group's recovery. | `video_receiver.rs:716-718` | S **Fixed: core: a frame that doesn't open is lost; keyframe fragments after completion and early parity (audit 2 D-8, D-10, D-11)** (kept for its frame: at most 4 per sender, aged out with the stale timeout) |
| D-12 | untested | S3 | No self-test loses, reorders or duplicates packets between a streamer and a viewer on the stack (`voice-stall` stops the stream; it drops nothing). The unit tests cover in-order loss per group with MLS sealing (`video_pipeline.rs:634-745`), parity before the last data packet, short tails and bounds, but not a fragment after FEC completion (D-10), parity before the first fragment (D-11), or pacing at 120 fps on a real socket (`high_fps_paced_keyframe_stays_bounded_within_frame_budget` is 60 fps). **Owner**: a 60 and a 120 fps share between two machines with `tc netem loss 2% reorder 1% duplicate 0.5%` on one side, by eye. | `crates/decibell-core/src/media/video_receiver.rs:1171-1640`, `video_pipeline.rs:581-745` | M **Fixed: Streams over a lossy link and through NVENC in self-tests; the share's counters (audit 2 D-12, D-3)** (the seam is compiled out of the ship build: a const assert, the ship check, check-ship.sh; the string is absent from a built ship binary and present in the test one; `voice-watch-lossy` at 2 % loss / 1 % reorder / 0.5 % duplication: FEC rebuilt 79 frames in 20 s, 0 deltas without their reference, 55.6 of 60 pictures / s; the unit cases of D-10 / D-11 and pacing at 120 fps on a real socket are in the core) |
| D-13 | question | S3 | Pacing now applies at every frame rate (before `a1ee793e`: 20 fps and below) and runs on the encoder thread itself, which sleeps up to 40 % of the interval before it can encode the next frame while capture keeps a queue of one (`e2fd1b3a`). At 120 fps any frame over 24 datagrams (~25 KB, i.e. above ~24 Mbps) is paced every frame. CLAUDE.md's "1080p120 and 1440p120 hold on an RTX 4080" was measured before both commits. Re-measure 1440p120 / 4K120 at the presets' bitrates (frames sent vs captured). | `video_pipeline.rs:76-104,217-224`; `encoder_thread_linux.rs:416`; `encoder_thread.rs:293`; `capture_pipewire.rs:73` | M **Fixed: gpui-client docs: audit 2 D's stream fixes marked; encode, pacing and malloc-pin measurements (D-13, D-26, D-14)** (measured, HANDOFF §4: at the presets' bitrates nothing is paced at 60 or 120 fps; 1080p120, 1440p120 and 4K60 hold, 4K120 doesn't; no change proposed) |
| D-14 | question | S4 | Parity adds 20 % more datagrams, each a full 1,243 bytes even when its group is short (a 2-chunk frame doubles), on top of the bitrate the person chose; Go Live's "Data saver: a third of Smooth's bandwidth" and the bitrate field don't say so. Separately, viewers still send NACKs every 40 ms that no sender serves (the streamer's receive path has no NACK branch, and `DELIVERY_HOLD` 25 ms gives up before the first NACK), which is upstream traffic for nothing (predates `a1ee793e`). | `video_pipeline.rs:262-271,330-346`; `video_packet.rs:370-378`; `video_recv.rs:81-107`; `video_receiver.rs:39,579`; `mod.rs:776-781` | S (NACKs measured, HANDOFF §4: none in a clean session and none at 2 % loss: the gap is given up before a NACK is due; the question stays the owner's) |

### 8.10 Stream ducking (native only)

The envelope matches the row for **one** watched stream (60 ms attack, 0.5 s hold, 320 ms release, amount 0–100 %
from Settings or the menu, saved and re-applied at each session start: `decibell-model/src/actions/voice.rs:445-452`;
not while deafened; a peer we muted, gain 0, doesn't count: `pipeline.rs:1563-1566`). It is wrong for two or more.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-15 | bug | S2 | One `StreamDucker` serves every watched stream and is stepped once per **decoded frame of each peer's stream**, not once per 20 ms. With two watched streams that have sound, the envelope moves two steps per tick, so the hold is 250 ms and the release 160 ms, and each stream's next frame starts one step away from where its previous frame ended: a gain jump at every frame boundary during attack (up to a third of full scale per step) and release (1/16 per step), i.e. zipper / clicks on the stream sound, which CLAUDE.md's audio rule forbids. With one stream the steps are per 20 ms of its audio, as intended. Not heard (no ears here); by reading. | `crates/decibell-core/src/media/pipeline.rs:462`, `:1568-1585` (per peer), `:2455-2474` (per frame), `:2555-2557`; `StreamDucker::step` `:2412-2433` | S **Fixed: core: mix every watched stream's sound and duck the mix once per 20 ms (audit 2 D-15)** and **core: soft-limit the stream mix while two or more streams sound together (audit 2 D-15 follow-up)** (worse than read: the watched streams shared one ring, so a second stream with sound was never heard; now mixed, the ducker steps once per 20 ms of the mix, sample-exact tests for one to three streams; the owner's listening test is in HANDOFF §6) |
| D-16 | untested | S3 | No self-test for any rule: the Settings → Audio switch and amount, the menu's row and slider, a watched stream's level dropping while a peer talks and returning (`voice-stream-audio` already reads a stream's level from a sink monitor and could), no ducking while deafened or for a muted peer, two streams (D-15). The unit test drives one envelope in isolation. **Owner** (audio rule): the two-person listening test, with two watched streams. | `pipeline.rs:3263-3290`; `decibell-voice/src/selftests.rs` (no `ducking` probe used) | M **Fixed: Self-tests: stream ducking seen working, one stream and two, against its documented steps (audit 2, D-16)** (`voice-ducking`, `voice-ducking-two`: a talker's voice and the streams' tones recorded together from the null sink; floor, attack, hold and release measured at 80 % and 40 %; none while deafened, for a locally muted talker, or switched off; two streams on one envelope) |

## §9 App, settings and shell

### 9.1 Settings → Account

Holds apart from D-21: `settings-rename`, `settings-rename-refusals`, `settings-password-wrong`, `settings-password`,
`settings-log-out`, `avatar-editor`, `shell-signout` and `voice-log-out-stream` passed today (`settings-rename` on its
second run; the first failed while the desktop was locked). One finding of 9.15 lands here: the "New sign-in to your account"
toast (20 s) and "Username changed" / "Password changed" (5 s) lie over the Account card's "Change username · Change password" (D-21).

### 9.2 Settings → Devices

Holds: `settings-devices-signout`, `settings-devices-sign-out-all` and `settings-new-sign-in-toast` passed (the last on
its second run). The "Device signed out" / "Signed out" toasts a sign-out raises lie over the list's first rows while
Settings is open (D-21, by geometry; not measured).

### 9.3 Settings → Appearance

The four themes, Pure Black the default, unknown ids opening as Pure Black are unit-tested
(`decibell-theme/src/lib.rs` tests `theme_ids_match_the_generated_tables`, core `default_settings_are_the_serde_defaults`;
not run here: no builds). Every colour the owner's new UI draws comes from theme tokens (the spatial stage
`decibell-voice/src/spatial.rs:150-214`, the stream menu `menus.rs:779-789`, the toasts `decibell-ui/src/toast.rs:298-316`,
the audio tab, the Studio badge); only the scrims over video use white / black, as Electron's did. Hovers are plain
GPUI `.hover()` styles (`decibell-settings/src/rows.rs`, `decibell-ui/src/button.rs` in `9bb797c2`), with the focus
rings kept. `themes` and `settings-appearance-apply` passed on their second runs (the first runs failed while the desktop was
locked: `themes` drew 0 frames for its first switch, `settings-appearance-apply` timed out waiting for the tab);
`regional` passed.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-17 | untested | S3 | (a) No self-test starts a fresh profile and reads Pure Black (only the unit mapping above). (b) The Pure Black pair's own chrome (flat server tiles with a 1 px border and a 2 px bar under the active one, no glow; the accent rail on the active channel; the guide line beside voice members; thinner icon strokes; One Dark code colours; OLED's greys and shadows) and the instant hover colours have no self-test. (c) Nothing checks that every screen is readable in each of the four themes: `themes` counts frames, and `docs/captures.md` predates the Pure Black pair. **Owner**, by eye: each theme on the main view, a voice channel with streams, Settings (every tab), a modal, the image viewer, a toast of each severity. | `decibell-shell/src/server_bar.rs:154-197,290-345` (`zed_server_tiles`); `decibell-theme/src/native.rs`; `decibell-app/src/selftests.rs:226-284` | M | **Fixed (a) and (b): gpui-client themes: a fresh profile draws Pure Black; the Pure Black pair's chrome and instant hovers in pixels (audit 2: D-17 a, b); (c), the capture set, is another agent's** **(c) Fixed: gpui-client tests: the capture set's 23 screens draw in each of the four themes in their own colours, and what T-1 to T-4 fixed stays fixed (audit 2, D-17 c)** (the set: `docs/captures.md`; by eye: `docs/audit2-themes.md`)

### 9.4 Settings → Privacy

Holds: `settings-privacy-dms`, `settings-crash-banner`, `settings-e2ee`, `dm-e2ee-keys`, `gif-picker` (Unfiltered GIF
search), `content-embed` (link previews), `idle-x11` and `session-lock-away` (Show me as Away) passed today (`gif-picker`
and `content-embed` on their second runs). The owner changed only its hover styles (`9bb797c2`). A real screen lock is
the owner's.

### 9.5 Settings → Audio

The tab draws every control the row lists, each applied through the core at once and saved through the settings
debounce (`decibell-model/src/actions/voice.rs`, `change` then `fire`). `settings-audio-meter`, `settings-audio-in-voice`, `settings-audio-in-call` and `voice-audio-tab` passed. The owner's additions
(`d20ecf33`) are untested and one of them misbehaves.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-18 | bug | S3 | In Studio Mode the speech-processing controls are drawn at 45 % opacity but stay live: Echo Cancellation, Noise Suppression and Automatic Gain Control still toggle (the change is saved and sent to a core that bypasses them), and the automatic-sensitivity switch is drawn as `auto_sens && !studio` (always off) while its click flips the saved `auto_sensitivity`: a click changes the setting with nothing on screen moving, and the flipped value takes effect when Studio Mode goes off. | `decibell-settings/src/tabs/audio.rs:984-996`, `:1027-1043` | S | **Fixed (the auto-sensitivity switch): settings audio: the dimmed auto-sensitivity switch is inert in Studio Mode; the Reset links are tab stops (audit 2, C-25 first half, D-20)**; **Fixed (the three dimmed processing controls, owner decision a3):** `processing_change` gates Echo Cancellation, Noise Suppression and Automatic Gain Control while Studio Mode is on (`the_processing_controls_change_nothing_in_studio_mode`, extended `voice-studio`).
| D-19 | untested | S3 | No self-test for Input Volume or Output Volume (0–200 %, Reset to 100 %), Hear myself, the Enhanced segment (DeepFilterNet3), the Auto / Active badge, the Clipping badge, the push-to-talk sounds switch, Studio Mode, Spatial Audio, Stereo stream audio, or stream ducking and its amount (`settings-audio-meter`, edited in `d20ecf33`, only turns auto sensitivity off and clicks Off / Standard). Studio Mode, Enhanced, spatial audio and ducking change what is heard: CLAUDE.md's audio rule needs a sample-exact test and the owner's listening test for each. | `decibell-settings/src/tabs/audio.rs:402-464,700-760,850,898-1107`; the probes `audio-studio-mode`, `audio-spatial-audio`, `audio-ptt-sounds`, `audio-stream-ducking` exist but no test uses them | M | **Part A self-tested: voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`settings-audio-controls`: Input Volume 200 % +6.0 dB on the meter and the loopback, Output Volume 50 % −6.0 dB on the loopback only, Reset, Hear myself at the played level and silent when off, Enhanced building DeepFilterNet3, the Auto badge, Stereo stream audio's switch; `voice-auto-sensitivity`: Auto / Active; `voice-studio`, `voice-spatial`, `voice-stream-stereo`: the switches and what they do). Left for others: the Clipping badge and the push-to-talk sounds switch (part B), stream ducking (D-16)
| D-20 | missing | S4 | The "Reset" links (Input / Output Volume, ducking amount, and the stream menu's volume) are `div`s with `on_click`: no tab stop, no Enter / Space. | `decibell-settings/src/tabs/audio.rs:441-450`; `decibell-voice/src/menus.rs:830-840` | S | **Fixed: settings audio: the dimmed auto-sensitivity switch is inert in Studio Mode; the Reset links are tab stops (audit 2, C-25 first half, D-20)** (`settings-audio-controls`: Input Volume's Reset reached by Tab and pressed with Enter, the ducking amount's with Space)

### 9.6 Settings → Keybinds

Holds: `settings-keybinds-record`, `settings-keybind-mouse-guide`, `keybind-labels-layout` and `hotkeys-focused` passed.
The owner changed only hover styles (`9bb797c2`).

### 9.7 Settings → Network

Holds: `settings-network-caps`, `settings-network-leave` and `content-download` (the cap measured on a real download)
passed. Not changed by the owner.

### 9.8 Settings → Codecs

Holds: `settings-codecs` (assertions read: each switch reaches the core's codec settings and outlives a restart;
Refresh probes again), `voice-stall` (Codecs names the probed decoder) and `voice-golive-software` (Take stream with me)
passed. The AMD / Intel lists are the owner's.

### 9.9 Settings → About

Holds: `release_e2e.py` (24 / 24 today) checks the states, Check now, the failed-start notice read once, Open
release page and Restart through `UpdateHooks`. `settings-close-ways` passed too.

### 9.10 Settings windows

Holds: `server-settings-narrow`, `server-settings-leave-shake`, `window-state` (the visible 800 × 600 minimum on X11),
`settings-open`, `settings-idle`, `settings-close-ways` and `kit-modal` passed.

### 9.11 Auto-update

Holds against `PACKAGING.md` §6 on every point a loopback can check: `release_e2e.py` passed all eleven updater and
three apply cases today (no update; Check now; download staged and verified; never `releases/latest` or Electron's
files; a tampered file and a bad signature refused; resume after a cut; notify-only for a tarball / package install;
Open release page; Restart with `--apply-update` alone; the trial start; rollback remembered; the notice read once).
The feed's URL must be HTTPS on `github.com/<repo>/releases/download/` (`decibell-release/src/feed.rs:88-131`);
versions compare by semver (`version.rs`); `RECHECK_EVERY` is `None` like Electron (`update.rs:40`). Left for the
owner (`PACKAGING.md` §11): the signing key, a real tag run, an NSIS update and rollback, an AppImage update on a
desktop.

### 9.12 Deep links

Holds: `servers-join-link`, `deep-link-arg` and `single-instance` passed. A link clicked in a browser with the package
installed is the owner's.

### 9.13 Taskbar flash

Holds: `attention` (assertions read: KWin reports the unfocused ringing window as demanding attention and not
activated; no request under Do Not Disturb; none while the window has the focus) and `call-ring` passed. The X11
urgency hint is the owner's.

### 9.14 Crash reports

Holds against `PACKAGING.md` §7 on what a loopback can check: `release_e2e.py`'s ten crash cases passed today (one
scrubbed envelope with Electron's tags; an uncaught panic, the main thread's and an async core task's end the process
with one fatal report; a guarded section's and the blocking pool's are recovered; the Privacy toggle off and no DSN
send nothing; a segfault leaves a record sent once at the next start). Left for the owner: a real Sentry receipt and
symbolication (`sentry-cli debug-files upload`), a Windows SEH record.

### 9.15 Toasts

The store and the stack do what the row says: centred 158 px below the visible window's top, newest at the bottom,
the severity badge and outline, 5 s unless the sender sets another time ("New sign-in": 20 s,
`decibell-model/src/events/misc.rs:48`), identical toasts not stacked, a title-only toast closed by a click on it, a
toast with a body or action with its ✕ and link (`decibell-ui/src/toast.rs:163-406`). `kit-toast` passed today
(shown, dismissed by its timer, then no frame and no timer). The placement is the problem.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-21 | bug | S2 | Toasts are drawn above every layer (`TOAST_PRIORITY` 1000, above modals' 10), at a fixed 158 px from the window's top, centred, up to 440 px wide, and each card occludes what is under it; a title-only toast's first click only dismisses it. So for 5–20 s they cover the upper part of every centred dialog and every settings window. **Confirmed** (the self-tests close toasts first because of it): the "New sign-in to your account" toast (20 s) over Settings → Account's "Change username · Change password", the very thing it asks you to check, and "Username changed" over the same links; "Encryption unlocked" over the Go Live dialog's ✕. **By geometry, not measured**: every tab of user Settings, Server Settings and Channel Settings (the frame fills the window up to 1600 × 1120, so its first rows sit in the 158–200 px band, 158–240 px for a toast with a body, lower with several toasts): Devices' first rows under "Device signed out" / "Signed out", Codecs' switches under "Failed to update codec setting", Privacy's encryption controls under "Encryption keys reset"; a server-settings save refused. **Not covered**: the incoming-call card (56 px from the top, ~70 px tall). The row's 158 px is the owner's rule; where toasts go instead is his call. | `decibell-ui/src/toast.rs:199,235-247,320-337`; `decibell-ui/src/layer.rs:17-33`; `decibell-ui/src/settings.rs:295-309`; `decibell-settings/src/selftests.rs:633-640`; `decibell-voice/src/selftests.rs:2933-2938`; `decibell-voice/src/calls.rs:278-280` | M | **Built (owner decision a1):** toasts centre on the middle view 14 px under its header (46 px fallback without a shell, above dialogs as accepted by owner); "New sign-in" moved to a dismissible `Banner::notice`; `shell-toast-place` and `settings-new-sign-in-banner` added; `toast_coverage.rs` updated.
| D-22 | untested | S3 | No self-test clicks a title-only toast, presses a toast's ✕, pushes the same toast twice, or checks the position: `kit-toast` checks the timer and rest; the others read toasts' words from the model or close them with `dismiss_all`. | `decibell-ui/src/kit_tests.rs:888-940`; `decibell-shell/src/overlays.rs:396-414` | S | **Fixed: gpui-client toasts: an empty body is no body, a title-only toast closes from the keyboard; self-tests of clicks, the ✕, dedupe and position (audit 2: D-22, D-23, D-24)**
| D-23 | bug | S4 | The kit decides "compact" by `body.is_none()` and dedupes by exact `Option` equality, while the model treats no body and an empty body as the same toast: a sender passing `Some("")` gets a ✕ and an empty body line instead of a click-to-close card. | `decibell-ui/src/toast.rs:165-169,317`; `decibell-model/src/stores/toasts.rs:61-70` | S | **Fixed: gpui-client toasts: an empty body is no body, a title-only toast closes from the keyboard; self-tests of clicks, the ✕, dedupe and position (audit 2: D-22, D-23, D-24)**
| D-24 | missing | S4 | A title-only toast has no keyboard way to close it (a `div` with `on_click`, no ✕); Electron's every toast had a close button. It goes by its timer. | `decibell-ui/src/toast.rs:331-344` | S | **Fixed: gpui-client toasts: an empty body is no body, a title-only toast closes from the keyboard; self-tests of clicks, the ✕, dedupe and position (audit 2: D-22, D-23, D-24)**

## Cross-cutting: the memory changes of `e2fd1b3a`

What breaks when a cap is hit:
- **The 24 MiB shared image cache** (avatars, server pictures, stream posters, profile and settings previews):
  D-25 below. It thrashes once what one frame draws exceeds 24 MiB or 400 images.
- **GPUI's Linux dispatcher capped at four worker threads** (patch `0053`, `gpui_linux/src/linux/dispatcher.rs`).
  The client's 15 background spawns are CPU work (image decodes, the viewer's renders, the picture editor's crop,
  clipboard conversion) or async waits (D-Bus progress, screen-lock signals, a core reply): none blocks a worker
  (`grep -rn 'background_spawn\|background_executor().spawn' gpui-client/crates`). At the cap such work queues; nothing
  deadlocks. Not measured: a burst of decodes (a channel of large images) delaying the viewer's render. Windows and
  macOS keep their own dispatchers (the patch touches `gpui_linux` only).
- **glibc `M_MMAP_THRESHOLD` 128 KiB / `M_ARENA_MAX` 4 before `main`**: D-26.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| D-25 | bug | S2 | When the images one frame draws exceed the budget, `evict` removes the least recently used entries, which are then images drawn earlier **in the same frame**; their atlas tiles are dropped, the next frame asks for them again, a new decode starts, its completion re-renders the view, and that render evicts the next one: a decode / render loop at rest, with pictures flickering to their placeholders, against "no frames while nothing changes". Decoded sizes make the budget small: a server picture is 880 × 302 (1.0 MiB) in the server bar, an avatar 256 × 256 (0.25 MiB), a poster 960 px wide (~2 MiB). Twelve communities with pictures plus a member list of forty avatars, or eight streamers' posters (a full channel) plus a member list, pass 24 MiB. Not reproduced (the stack has three communities); found by reading. No test draws more than the budget at once. | `decibell-common/src/image_cache.rs:114-163,196-220`; `decibell-shell/src/server_bar.rs:72-93,186-197`; `decibell-picture-editor/src/lib.rs:143-160`; `decibell-voice/src/tiles.rs:391`; tests `image_cache.rs:485-535` show one image at a time | M | **Fixed: gpui-client image cache: what a drawn element uses is never freed (audit 2: D-25, A-6, B-10, A-7)** Decoded sizes unchanged, by measurement of where they are drawn: a server picture (880 × 302, 1.0 MiB) is 6.9× the server bar tile's width at 1× (3.4× at 2×), but the same entry draws the invite banner, 432 px wide (864 device px at 2×); an avatar (256 × 256, 256 KiB) is drawn 32 to 80 px wide (8× to 3.2× at 1×); a poster (960 px wide) fills voice tiles that reach that width. A smaller decode would not draw pixel-identically: GPUI samples the atlas bilinearly, without mipmaps.
| D-26 | question | S4 | `M_MMAP_THRESHOLD` pinned at 128 KiB turns every allocation of 128 KiB or more into `mmap` + page faults + `munmap`: the sealed keyframe (D-9), the keyframe's description prefix (`encoder_thread_linux.rs:399-410`), unpooled captures (D-4), every image decode. That trades RAM for CPU on exactly the paths the resource rules watch; nothing in `HANDOFF.md` §4 measures CPU or wake-ups after `e2fd1b3a`. Measure a 1440p60 share and a scroll through `#clips` before and after. | `decibell-app/src/main.rs:10-31` | S **Fixed: gpui-client docs: audit 2 D's stream fixes marked; encode, pacing and malloc-pin measurements (D-13, D-26, D-14)** (measured, HANDOFF §4: the pin saves ~40 MB private during a 1440p60 share; its CPU cost is below this busy machine's noise; the decision is the owner's, after a quiet-desktop rerun) |
