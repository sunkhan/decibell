# Decibell GPUI client — hand-off

The native desktop client: Rust + GPUI (Zed's UI framework) over the shared core `crates/decibell-core`.
The Electron client (`electron-client/`) keeps shipping until this one reaches parity and is the reference
for every behaviour. Owner decision 2026-11-26: GPUI, not Qt (`qt-client/` is the set-aside spike).

**Read first**: `CLAUDE.md` (every standing decision applies), the design record
`docs/superpowers/specs/2026-11-26-gpui-native-client-design.md`, then this file. Reference while working:
`gpui-client/docs/gpui-notes.md` (GPUI at the pin, with source lines), `gpui-client/docs/video-design.md`
(the stream path), `gpui-client/PARITY.md` (the checklist), `docs/FEATURES.md`, `ARCHITECTURE.md` §7.3,
`electron-client/HANDOFF.md` §5 (native gotchas apply here too).

## Resume here (state on 2026-11-29, afternoon: every row closed and verified at build level; the quiet-desktop run and the final report are left)

**Read this section, then `PARITY.md`.** Nothing else is needed to continue. The local stack is up unless the
machine restarted (`tools/dev/local-stack.sh status` / `up`); a reboot also empties `/tmp` (nothing that matters
lives there).

### State on 2026-12-02: read this first (what follows it is from 2026-11-29, ten of the owner's commits ago)

The owner worked on the branch himself (with another tool) from 2026-11-30 to 2026-12-02 and published release
candidates `native-0.9.4-rc2` to `rc5` (pre-releases; `releases/latest` is still `ev0.9.4`). Head `1acfc293`.
None of `HANDOFF.md`, `PARITY.md`, `docs/FEATURES.md`, `CLAUDE.md` or `docs/captures.md` was updated with it,
so every statement below about themes, the voice stage, toasts, image caches and the audio path may be stale.

**What was added** (commit messages have the detail: `9bb797c2`, `e2fd1b3a`, `a1ee793e`, `2e4afc77`,
`844df37e`, `d20ecf33`):
- **Themes: four now**, Pure Black (default), Pure Black (OLED), Nocturne, Matinee. Graphite, Graphite Light
  and the three Console themes are gone; the two Pure Black themes do not exist in Electron (the core's
  `AppSettings::theme` defaults to "" so each client picks its own). IBM Plex Sans is bundled for them.
- **Core, shared with Electron** (+6,500 lines): DeepFilterNet3 noise suppression beside RNNoise, an AEC
  loopback path, adaptive Opus FEC, Music / Studio Mode (stereo Opus, voice-packet flag `FLAG_STEREO` 0x08),
  2D binaural spatial audio, muted-speech and clipping detectors, push-to-talk cue setting; MLS periodic
  self-updates, a spoken Voice Privacy Code, a wider anti-replay window; XOR FEC per group of five video
  packets, burst pacing above 20 fps, PLI recovery fixes; glibc malloc tuning and smaller capture / encoder
  buffers.
- **Client**: the 2D spatial stage, Studio Mode and the new audio settings, a "You're muted" bubble, PTT cues,
  one unified voice grid with "Stop watching", Discord-style toasts, hover states as plain GPUI styles, a
  24 MiB bounded image cache for avatars, posters and previews (the leaks the 2026-11-29 review left open),
  tighter picture caches. GPUI patches `0052` (frame-pacer timer) and `0053` (image cache, four dispatcher
  threads, bundled fallback font).

**Checked on 2026-12-02** (the tree as found, with the uncommitted edits below): four `cargo check --locked`
configurations compile; 774 unit tests pass; `releases/latest` is `ev0.9.4`; rc5's unpacked tarball is
98.7 MB (rc4: 92.8; limit 104.2).

**Owner, 2026-12-02: "We are abandoning Electron, it not building correctly is not an issue."** So Electron's
bar is no longer a gate for this branch or for changes to `crates/decibell-core`; the item below is recorded,
not to be fixed. (To do with the docs: say so in `CLAUDE.md`, and take the addon out of the Windows Native
Check's `check` job so that workflow is green when the native client is.) **His order of work from here:**
(1) one full self-test run of the head, then fix or update what his changes broke; (2) bring `FEATURES.md`,
`PARITY.md`, `CLAUDE.md` and the captures in line with the client as it is now; (3) the full audit.

**Step (1) is done (2026-12-03).** Every self-test once on `7b45c6b0`: **264 of 269 passed**; of the five,
`video-vaapi` (the known intermittent), `media-idle` and `attention` passed on a rerun, and
`voice-golive-software` and `kit-toast` were test problems, fixed in `dcb3266d`'s three commits. The run before
it (`21bd717b`, 259 of 269) had ten failures: eight outdated or racy tests and two flakes. What the owner's
changes actually broke in the product was small, and it is fixed:
- at the bottom of a channel the newest row could end up to 1 px off the viewport's bottom in any theme (the
  last row's top and the content's end were rounded separately; `ListCore::snap`);
- the search date picker flipped its month under the pointer when a neighbouring month's day was hovered, so a
  click there picked another day (`decibell-search/src/menu_view.rs`; quirk 73: Electron does the same);
- an echo ask the core could not send, while the model still showed the community connected, withdrew the
  pending bubble on a guess (`decibell-model` `chat/history.rs`, `actions/chat.rs`, `actions/dm.rs`).
Everything else was the tests catching up with intended changes: toasts now sit 158 px down and cover a
dialog's ✕ or an Account link (the tests close them first), echo cancellation is on by default and removes
the test's own cue, auto sensitivity is on by default and the bar takes no drag while it is, the unified voice
grid moved the watch controls. **Tests that count frames or wake-ups at rest now retry a try the desktop
disturbed and report INCONCLUSIVE after three** (`kit-toast`, `call-share`): with the owner at the machine
they cannot all pass; a clean run needs the quiet desktop.

**For the owner, found on the way (product behaviour, his call):**
- A toast can sit over the top of a centred dialog for its whole 5 to 20 s, and the first click only dismisses
  the toast: the "New sign-in" toast covers Settings → Account's "Change password", the very thing it asks for;
  the "Encryption unlocked" toast covers the Go Live dialog's ✕.
- The unified voice grid can fill with streams and leave people with no tile and no "+N more" (the layout code
  does this; unclear whether intended).
- The fullscreen bar's "You're muted" bubble skips the no-Speak check the user panel's has.
- In Studio Mode the speech-processing controls are drawn faded but stay clickable.

**Step (3), the audit (restarted from scratch on the owner's word, 2026-12-03): all four reports are in the
tree; the fixes were started and are paused (below).** Four auditors, reports only (`docs/audit2-{a,b,c,d}.md`: findings with
id, kind, severity S1–S4, evidence, fix size) and their rows of `PARITY.md` corrected to what they could
verify, which is why the count fell (43 done / 13 needs owner / 47 partial with all four in, 106 findings; it
was 64 / 24 / 15): a row whose rule has no test that was run is `partial` again.
- **A (§1–§4): landed, 20 findings.** One S1: A-20, a silent resume at central reconnects every community and
  throws the user out of voice (read, not reproduced; the core's, so Electron 0.9.4 has it too). S2: A-6 (the
  image cache frees tiles other panes draw), A-1, A-13, A-15, A-16.
- **B (§5–§6): landed, 19 findings**, none above S3: B-10 (the image cache again), B-2 (an invisible modal
  when a channel goes while its settings are open), B-15 / B-16 (picture decodes: the cap of two doesn't hold
  while scrolling; no size limit on network pictures), B-4 (online members wait minutes for a rotated key).
- **C (§7 voice): landed, 41 findings**, no S1; the four S2 are the owner's new audio features without the
  sample-exact tests CLAUDE.md's audio rule asks for (Studio Mode, spatial audio, the system echo reference,
  automatic sensitivity).
- **D (§8–§9): landed, 26 findings**, no S1; S2: D-15 (stream ducking with two streams), D-25 (the image
  cache's decode loop: same cause as A-6), D-8 (a video frame under an epoch the viewer lacks smears until the
  next keyframe), D-21 (toasts over dialog controls: the owner's design, his decision).

**The fixes (2026-12-04, 18:10): every piece of audit 2's fix round is landed** (head `4f1b67fe`: the four
`cargo check` configurations, `cargo clippy --workspace --all-targets -- -D warnings`, `tools/win-check.sh`,
1,555 unit tests in the workspace and the core, all passing on the combined tree). Running now: (1) a full
self-test run of that head on the private display, in `.worktrees/land` (log and per-test logs under
`~/.cache/decibell-dev/scratch/full3/`); (2) the last loose ends the agents reported (`brief-last.md`, seven
items, `r2-signin`, `wip/fix2-last`). Then: `PARITY.md` reconciled against that run (`brief-parity.md`, in
`r2-chat`), a last full run on the final head, the Windows Native Check on GitHub seen green (red since the
chat fixes landed; the fix is in), then the quiet-desktop run on the owner's word.

**Tell the owner (2026-12-04):** the off-screen compositor that was started by hand that night (twice: 05:10
and 14:58), before the wrapper had its own mode, ran without a configuration directory of its own, and KWin
wrote an output named `Virtual-0` and two setups that include it into his `~/.config/kwinoutputconfig.json`.
His real outputs' entries (DP-2, DP-3) are untouched and those entries apply only to an output of that name,
which his session never has. The compositor is stopped; the wrapper's mode uses private directories. The
entries were not removed: his file, his decision (offer: delete the `Virtual-0` output and the setups that
reference its index).

| brief | findings | state |
|---|---|---|
| `brief-voice-tests.md` | C-20, C-27, C-3, C-12, C-18, C-40 | **landed** (`c2920efc` … `64a217c7`). Studio Mode and spatial audio sample-exact against libopus's decode, plain and sealed; echo down 64.9 dB with one stage and 53.8 dB cascaded; the replay window against a reference model. C-40: every member keeps sealing with the epoch it had for 500 ms after merging a commit that removes nobody (receivers keep two past epochs, 2 s each); a removal still switches at once; no packet lost for members merging 0–10 packets apart. Measured on the stack: the last member merges 0.2–1.0 ms after the first. New finding C-42 (a question): with Standard noise suppression a slammed door and loud typing open the automatic gate |
| `brief-voice-core.md` | C-15, C-4 … C-7, C-21 … C-24, C-28, C-11, part of C-8; C-10 not fixed | **landed** (`7baff925` … `7c4a84d1`). The echo reference off the voice thread, following the OS default, falling back when its stream stops; Studio Mode / Spatial Audio switched without a cut (the next frame fades out, the ring plays out, the change, a fade in); Studio Mode from the first open; the mixer without allocation for any number of peers. **The voice self-tests' guard** (`decibell-harness/src/test_audio.rs`): a test client captures from, and is linked to, nothing the test doesn't own, and the stream tap under `--check` links only the test's own processes; the whole voice group (36) passed with it. C-24: the largest Studio frame measured 1,014 B against 1,171 B, so the encoder is not bounded |
| `brief-conn.md` | A-20, A-13, A-1, A-5, A-18, A-8, A-4 | **landed** (`e7d50d34` … `14106b83` as picked). A-20 reproduced before the fix (`voice-central-resume` failed on the old code), fixed (a central sign-in hands communities that have a client the fresh token and connects only the others), and covered five ways (watching, streaming, two resumes, a rename arriving through the renewed token, one community down at the same time; a DM call across the cut). Every community has a tile at all times; one that can't be reached says so, retries, and a click retries now; a changed certificate (a community's, or central's mid-session) opens the re-trust prompt. New core event `connect_failed` (90 routed events with `voice_studio_mode`) |
| `brief-app.md` | D-25 + A-6 + A-7 + B-10, D-22 … D-24, D-17 a / b; D-21 measured | **landed** (`776811ae` … `94691f66`). The image cache: each element that draws a picture keeps a claim on it in its element state, a claimed picture is never freed, `remove_image` gives up only the caller's claim; no GPUI patch. Before: 320 frames in 10 s at rest over budget; after: 0. Idle RAM unchanged (149.6 MB against 148.5). `docs/toast-coverage.md`: 53 of 156 toast placements lie over a control (the owner's decision) |
| `brief-streams-core.md` | D-15, D-8 … D-11, D-2, D-4, D-9, D-12, D-3; D-13, D-26, D-14 measured | **landed** (`1f5c89f9` … `a4497132`). Watched streams are mixed (before, of two with sound only the first was heard), ducked once per 20 ms, soft-limited when two or more sound together (one stream sample-identical to before); a frame that doesn't open is a lost frame (discontinuity and a keyframe request); the NVENC capture buffer can't be freed while the encoder reads it; self-tests `voice-watch-lossy` (a dev-only impairment seam, compiled out of a ship build) and `voice-golive-nvenc`. 4K120 doesn't keep up (its encode takes the whole frame interval); a resize of the source mid-stream stays an owner check |
| `brief-chat.md` | B-2, B-16, B-15, B-17, B-4, B-13, B-11, B-3, B-5 and the missing tests | **landed** (`1ef7dc00` … `8f6885d5`). A settings window whose channel or community goes closes itself; network pictures refused over 32,768 px a side or 2²⁶ px before any allocation (a 72-byte PNG made the old decoder allocate 275 MB); a decode keeps its slot until it ends; B-4: the rotation in the audit's run came from other tests' throwaway accounts leaving, and a rotated key now goes first to who posted or is known to hold keys, published at once and then every 2 s (`composer-vault` 20 of 20); the retention sweep's tombstones reach a loaded list (a real defect the new test found); `chat-geometry` stores row tops and heights for 4 themes × 13 text sizes at scales 1 and 2 with zero tolerance (only the one-line grouped row is justified from the tokens: the rest are as built) |
| `brief-voice-ui-a.md` (with `brief-voice-ui.md`) | C-25 / D-18, C-29 … C-32, C-41, D-20; self-tests of Studio Mode, Spatial Audio, automatic sensitivity, the echo defaults, Settings → Audio (D-19) | **landed** (`8d14fb49` … `c09b0988`). The product fixes are in. Its self-tests found **four audio defects in the core, C-43 … C-46** (in `docs/audit2-c.md`): `voice-spatial` fails every run on C-45, `voice-echo-reference` failed 7 of 8 on C-46, `voice-stream-stereo` 1 of 4 on C-44; `voice-studio`, `voice-auto-sensitivity`, `settings-audio-controls` pass |
| `brief-voice-core-2.md` | C-45 (a voice at the wrong pitch after Spatial Audio is switched mid-session), C-44 (stereo stream sound swapped after the switch), C-43 (saved "Stereo stream audio" never reaches a new engine), C-46 (echo cancellation in the self-test: the rig or the product?); and a question: do streams open at 44.1 kHz on 48 kHz devices | **landed** (`a1c0f6db` … `0ca68828`). **The mic shown muted while it was sent:** mute and deafen were kept in three places; now one record (`media/mic_state.rs`), and a test over every ordering of up to four changes on a real engine (before: 106 of 1,252 steps showed muted while voice went out; now 0); self-test `voice-mic-state`. C-44 fixed (before: ears swapped after 160 of 320 switch phases, and a click at every switch). C-43 fixed (every Settings → Audio value checked for a new session, call and rejoin). C-45 was the test's steady tone (Opus DTX turns it into comfort noise after about 1 s): the receive path matches a path started in the target layout sample for sample at 48 and 44.1 kHz; four smaller defects of the switch fixed on the way. C-21: removing any one of 17 product lines of the switch now fails a test. C-46 was mostly the rig (the echo reached the microphone no later than the reference): in a simulated room echoes 20 and 60 ms late are removed by 36–78 dB; at 150 ms removal fell to about 16 dB in 2 of 6 runs, unexplained. **Measured for the owner:** every Linux stream opens at 44.1 kHz (cpal's ALSA default); AEC3 cancels nothing whose reference is even 5 ms late, and about 64 dB with it 0–400 ms ahead. **Incident:** for about three minutes one test put the echo-reference loopback on the owner's headset monitor (a stand-in sink that didn't exist; the guard caught it, nothing kept or sent; that part of the test is removed) |
| `brief-voice-ui-b.md` | self-tests C-34, C-36, C-38, C-39, C-2 (the grid), C-16, C-17, C-19 | **landed** (… `334d3ff2`). Eight new self-tests, three passes each (`voice-muted-bubble`, `voice-ptt-cues`, `voice-stats-popover`, `voice-privacy-code`, `voice-no-speak`, `voice-no-keys`, `voice-grid`, `settings-audio-clipping`); the self-tests' mic-test wrapper now forwards clipping and the gate. Left to part A: the meter's red fill |
| `brief-shell.md` | A-15, A-16, A-9, A-11, A-19, A-3, A-10, A-14, A-17 | **landed** (`5b7e75b2` … `e7a84e98`). The server bar: Home and Browse pinned, the tiles between them in the kit's new `ScrollStrip` (wheel in either axis, edge fades, the active tile kept in view, no frames at rest); the bar and the DM list take the keyboard (ring after keyboard input only); the owner isn't offered Leave and every leave settles on the community's answer; an edit that can't go out (DM or channel) keeps the editor and says why; self-tests `shell-bar-overflow`, `dm-echo-watchdog`, `accounts-rejoin-refused`, `shell-members-pages` |
| `brief-streams-ui.md` | D-1, D-5, D-7, D-16, A-12 | **landed** (… `26f1d823`, with a stacking fix: two branches had both changed the stream menu's Reset link). The stream menu opens from the keyboard (the menu key, Shift+F10) and works as the kit's menus; eight self-tests (`voice-stream-menu`, `voice-stream-menu-keys`, `voice-fullscreen-bar`, `call-stream-menu`, `voice-ducking`, `voice-ducking-two`, `voice-golive-layout`, `voice-golive-layout-grid`). Ducking measured at 80 %: floor 0.20, down 35–60 ms after the voice and at the floor 50 ms later, back up 595–640 ms after it ends. **It found a core defect: `set_mute` while deafened can leave the mic live while shown muted** (given to `voice-core-2`) |
| `brief-hygiene.md` | tests that fail under load (decibell-video's starvation and HEVC allocation tests, the core's `a_slow_default_output_lookup…`), workspace clippy (red since the owner's commits), the audio guard on every test that opens a stream, the GStreamer test source that stops after a few frames | **landed** (`f2a29dd9` … `4f1b67fe`). The three load-dependent tests made deterministic (20 of 20 each beside a release build); workspace clippy clean again (the core: 126 lints left, 36 of them `chunks_exact` in audio code and left alone); **the audio guard around every self-test** (it caught two people tests whose headless peer opened the owner's headset and microphone: fixed); the server bar's pictures through the decode bound (V-2); `ready()` mutes, waits, then deafens; the Windows stub; **`tools/selftest.sh --private-display`** (its own `kwin_wayland --virtual`, socket, D-Bus and config directories, stopped by process group; `DECIBELL_SELFTEST_DISPLAY=private` for agents; eleven tests listed in `REAL_DISPLAY` with reasons still run on the desktop). The whole suite on it, on the build of 15:05: 306 of 318 (3 the audio defects fixed since, 2 the people peers, 1 passed on rerun, 6 real-display only); the voice group and touched tests on the final head: 68 of 68. Reported and passed on to `brief-last.md`: nickname-echo timeouts, two tests failing only on the private display, role menus offering what the server refuses, the gated stack tests on the desktop's devices, a pacing test that fails under load |
| `brief-verify.md` | an independent check of the S1 / S2 fixes and the risky ones (crypto, unsafe, the audio path): a report, nothing fixed | **landed** (`docs/audit2-verify.md`). Of 22 fixes: 13 hold, 7 hold with a caveat, 0 do not hold, 1 test is not real (A-16's), and C-21's tests don't test most of its fix. Sixteen were proved by reverting the fix and watching its test fail. No memory-safety or key-exposure hole in the unsafe and crypto changes. **New: V-1 (S2), introduced by A-20's commit: any refused reconnect drops the membership at central without reading the error code (an expired token after a long sleep takes that path)**; V-2 (the server bar's pictures skip B-16's caps); V-3 (S4: a join racing the core's connect loop) |
| the review's follow-ups (a message to the connections agent, resumed) | V-1, V-3, A-16's test, a core test for A-5 and for A-20's switch, B-4's recipients checked against the viewers' list | **landed** (`8d2acc68` … `4bc65c47`). Only `not_member` and `banned` drop a membership; on `auth` the client keeps it, never presents a token it knows has expired, and signs in with central's next one (`accounts-community-stale-token`); a client set aside by a join stops its loop and router; a rotated channel key is sealed ahead only to members the community lists as viewers now. V-2 is in `brief-hygiene.md` (item 6); C-21's tests went to the `voice-core-2` agent |
| `brief-captures.md` | the capture set for the four themes (D-17 c), last: after the UI fixes | **landed** (`8c899c8a` … `e12a8051`). 23 screens × 4 themes (92 captures, drawn headless from the screen fixtures, which mirror the stack's seed) and 36 pairs beside Electron for Nocturne and Matinee; `docs/captures.md` is a screen × theme table; `docs/audit2-themes.md`: 14 findings, T-1 … T-5 fixed (the DM row's unread count over the status dot, "2 streams" wrapping, the spatial stage ignoring nicknames, two capture faults), T-6 … T-14 for the owner (Matinee's invisible slider tracks, white text on light green / pink, and others); `tests/theme_screens.rs` |

Questions the audits raised that are **the owner's to answer** (nobody changes these): where toasts sit
(A-2 / D-21); people hidden when streams fill the voice grid (C-1); whether the whole-system echo reference
dulls a headphone user's speech (C-9); "automatic" sensitivity without noise suppression (C-13); a stereo
sender placed to one side (C-33); the fullscreen "You're muted" bubble without the no-SPEAK check
(C-35 / D-6); what counts as clipping (C-37); whether Studio Mode's dimmed controls should be dead (C-25);
parity's 20 % on top of the chosen bitrate and NACKs nobody serves (D-14); keeping a token to finish a logout
that couldn't reach central (A-4).

Landing: each branch with `tools/land.sh pick wip/fix2-<name>` in `.worktrees/land` (reset it to the head
first), the four `cargo check` configurations, fast-forward, push. **The frozen test binary of the audit is
`.worktrees/land/gpui-client/target-nolto/release/decibell` (head `52052311`): don't rebuild `target-nolto`
there while a fix agent might still be using it (none should: each builds its own).** After the fixes: a full self-test run, then the quiet-desktop run. Still open in
step (2): the capture set for the four themes (Nocturne and Matinee beside Electron's, the Pure Black pair
alone). A locked screen makes every drawing self-test fail (not INCONCLUSIVE): the owner's session locked
itself 15:40–16:03 during the audit and each auditor reran what failed.

**Broken or unknown:**
- **Electron's bar fails, and CI's Windows Native Check is red on `d20ecf33` and `1acfc293` (job `check`).**
  (1) `electron-client/native/Cargo.lock` was not updated for the core's new dependency (`dfn3_rs`), so
  `--locked` refuses. (2) With the lock resolved, **the core does not compile for the addon**:
  `crates/decibell-core/src/api/voice.rs:654`, "the trait bound `f32: FromNapiValue` is not satisfied" (a
  `#[napi]` value of type `f32`; napi takes `f64`). The Electron client cannot be built from this branch until
  both are fixed, and the Electron renderer knows none of the new settings.
- **The self-tests have not had a full run since `b254150c`** and barely changed (50 lines) while themes, toasts,
  hover handling and the voice stage did: expect failures; nobody knows which.
- **Uncommitted work in the tree, not ours**: `crates/decibell-voice/src/calls.rs` and `focus.rs` (the call
  stage's stream volume moved to `VoiceUi`). Leave it; commit by path only.
- Untracked build products in `aur/decibell-gpui/` (rc2 to rc5 tarballs and packages): not for the repository.

**What this does to the goal's evidence** (owner decisions needed): "all seven themes beside Electron's" no
longer exists as a set (four themes, two of them native-only); the client now has features Electron lacks
(Studio Mode, spatial audio, DeepFilterNet), which `FEATURES.md` and `PARITY.md` do not list; every new
audio feature falls under CLAUDE.md's audio rule (sample-exact test and the owner's listening test).

**Still pending from before:** the quiet-desktop run (`tools/final-quiet.sh`), the full audit (three fresh
agents), the listening test of the ALSA device routing.

### Where everything is

| What | Where | State |
|---|---|---|
| **The pushed head** | `gpui-client` = `origin/gpui-client` (see `git log -1`) | Every round 1 and round 2 slice is on it. Windows Native Check and the Native Client Release dry run are green on `05c5effc` (the last commit that changes the client's code). |
| **In flight** | nothing | Every agent's work is landed. `.worktrees/perf` (`wip/perf-watch`, the measurement tooling) and `.worktrees/r2-voice` (`wip/flaky`, the flaky-test fixes) are landed too. |
| **Landed worktrees, removable** | `.worktrees/r2-app`, `r2-signin`, `r2-people`, `r2-voice`, `captures`, `land4`, the `wip/windows` one | Everything in them is on the head (`git cherry refs/heads/gpui-client <branch>` shows only `-`). Each holds a `target-nolto/` test build; remove them when disk is wanted. The owner's trial binary is the **main tree's** `target/release/decibell`: rebuild it after landings (`tools/verify-tree.sh` does). |

### Owner's plan (2026-11-29, his words: "the client needs to be perfect")

- **Release candidate 1 is published** for him and his friends to test on Windows and Linux until then:
  <https://github.com/sunkhan/decibell/releases/tag/native-0.9.4-rc1> (a pre-release, not "latest"; how it
  was made, what it lacks and how to make the next one: `PACKAGING.md` §5 "Release candidates"). It runs
  against the live servers. **Expect bug reports from that testing**: fix them on the branch (the local
  stack still is the only place tests run), then publish `-rc2` the same way.
- **`aur/decibell-gpui/`** is the candidate as a pacman package for his CachyOS machine, installable beside
  `decibell-bin` (`makepkg -si` there; `PACKAGING.md` §5). Not pushed to the AUR: his call.
- **The quiet-desktop run waits for his word** (step 3 below); he turns automatic locking off himself.
- **A full audit, three fresh agents over every FEATURES §1–§9 row, when his weekly usage resets (about
  2026-12-02)**, then the fixes it finds, then the final report. Until then spend little: he was at 93 %.

### The outside review's findings: fixed by the owner in `cb6ff6fd`, reviewed 2026-11-29

`cb6ff6fd` (the owner's, made with another tool) fixes the findings below; `cf7edfcd` repairs what kept it from
building (it added `libc` to `decibell-media` without the lock entry, so every `--locked` build and both
workflows failed; its two gzip tests compared `Error::Terminated`'s Display text; clippy's reversed-range lint
in its input test). On that head: four `cargo check --locked` configurations, 423 tests of the fifteen touched
crates, clippy, `tools/win-check.sh` rc 0, 64 of 65 targeted self-tests (`shell-idle` inconclusive: the desktop
was in use), 24 of 24 release tests.

**Right as written:** the hover bar is drawn whenever `ChatSlots` is registered; a jump keeps its direction in
`pending_slide_from` and arms the slide only at the landing; `inexact` counts a row once (and is reset when a
full scan measures nothing); Select's Page keys with no options; `parse_utc` / `parse_float` on non-ASCII;
`amend` shifts or clears the IME's marked range, reversed UTF-16 ranges are normalised; D3D11VA asks
`cx.admit` and flushes, as the Linux decoders do; a fence timeout waits for the device to idle before anything
is destroyed (it reports the device lost, so the hub reopens instead of denying the backend); the picture
editor releases its textures on release; `breathing_ring` no longer leaks; the gzip reader caps the header
(64 KiB), empty members and input without output; `fetch_all` is capped at 256 MiB; call and focus timers end
with their stream; FFmpeg enums are range-checked before the transmute.

**Open after the review (owner to decide / the audit to pick up):**
- ~~`decibell-media/src/output.rs` was rewritten~~ **resolved in `3f53cd2f` + `c98b4712`** (the owner's tool,
  from a prompt written here; reviewed 2026-11-29): the file is back on its cpal path, and both it and the
  core name a chosen device in the ALSA PCM string (`pulse:DEVICE='<node>'`) instead of writing `PULSE_SINK` /
  `PULSE_SOURCE`. cpal 0.15.3 is vendored at `crates/vendor/cpal` for one constructor
  (`AlsaDevice::from_pcm_name`: it differs from crates.io's by that alone) and patched into all three roots.
  Checked here: no `set_var` / `remove_var` of those variables is left; the core's 471 unit tests and its new
  null-sink test (playback and capture land on the test sink, the environment untouched); Electron's bar;
  four `cargo check --locked` configurations; 322 tests of decibell-media / -model / -voice / -settings (the
  sample-exact ones unedited); Windows Native Check green. The self-tests and the ship check are the other
  tool's report (10 of 10, `check-ship.sh` passes), not rerun here. **It stays "needs owner" until the
  listening test in §6** ("Linux ALSA `pulse:DEVICE` audio routing").
- **Pictures still on GPUI's never-freed default path**: message-row avatars (`list/element.rs`,
  `list/view.rs`: `use_render_image`), **stream posters** (`Thumbnails::set` makes a new image about every
  15 s per stream and nothing releases the old one), the profile popout's preview, the account picture, Server
  Settings' picture. `UserAvatar`, the server bar and Browse go through the new `BoundedImageCache`.
- **The GIF cap is 64 megapixels**: 256 MiB a canvas, up to three copies per decoder and two decoders per
  picture. Lower it (16 to 24 MP).
- Brotli has no cap on input that produces no output (gzip has one now).
- No self-test reads whether the hover bar is *drawn* (they click by geometry): the bug would pass again.
- Not confirmed and unchanged in substance: the `measure_slice` loop. The review's suggestions on
  subscriptions, cached leaf views and focus frames are not done.

### What to do next, in order

Everything is landed and pushed; **nothing is in flight**. What is left is the quiet-desktop part of the final
phase, then the final report.

1. **Done, on `05c5effc` (2026-11-29, the code is unchanged since; later commits are `tools/perf` and docs):**
   `tools/win-check.sh --shaders` rc 0; 760 unit tests; the whole `cargo test --locked --workspace` 883 passed,
   0 failed, 67 ignored (104 test binaries); both flavours; `check-ship.sh`; 24 of 24 release tests; Electron's
   bar (typecheck 0 errors, `npx napi build` with 0 binding changes, smoke PASS, core 470 passed, addon 1);
   Windows Native Check green; the Native Client Release dry run green (manual run 46261302011). The ship
   build's tarball unpacked is **92.4 MB** (14 files; target ≤ 104.2). Logs:
   `~/.cache/decibell-dev/scratch/final/{tree.log,client-test.log,electron-bar.log}`.
2. **The self-tests on `b254150c`** (2026-11-29 morning): 255 of 269 passed first time, 12 more on one rerun.
   Most one-off failures were **the screen locker** (it came on at 10:58, fifteen idle minutes into the run: a
   window that isn't shown gets no frame callbacks; `regional`, `chat-hover`, `chat-live`, `voice-join`,
   `voice-speaking-idle`, `voice-mute` failed inside the lock). `call-out` (4 of 5 failing) and `regional` were
   test races, fixed in `05c5effc`'s three commits (5 of 5 each): a click goes to the last frame drawn, so a
   test waits for the *drawn* enabled button (`dm-call-enabled`, `wait_drawn`), not for the model.
   `call-share` had a real ordering race fixed (perf4 shared before our side was active); **its two frame-count
   failures ("13 drawn outside the overlays' fades", "43 frames drawn in 6 s at rest") never came back in 12
   runs and are unexplained**: the test now logs which views rendered and which stores notified, so the next
   failure names its source. `video-vaapi` (about one run in three on NVIDIA's VA-API shim) is still open.
3. **The quiet-desktop run: `tools/final-quiet.sh`** (about two hours, the owner away. **He says when, and he
   turns automatic screen locking off himself for it** (answered 2026-11-29: no `kde-inhibit`); don't start it
   on your own): the GPU driver's share
   (vkcube under `measure.sh`), `scenarios.sh electron all`, `gpui all`, `watch-2` for both clients (the
   Electron voice hooks exist since `02740efe`), `scenarios.sh compare --ship <unpacked tarball> --driver-mb
   <n>` (the table for every HANDOFF §4 target, idle RAM first, written to `tools/perf/results/compare.md`),
   then `tools/selftest.sh --all`. Rerun only the self-tests that fail. A quick (not for conclusions) run of
   the table on 2026-11-29: every target met except idle RAM on the total (121.7 MB against ≤ 113.9; met on
   what is ours with the driver's ~37 MB beside it).
4. **The second audit: decided, the full one, after the usage reset** (above). Why it matters: the first one found the sign-in
   page untypable after every earlier check had passed. Proposed: one agent on the highest-risk rows (§6 chat,
   §7–§8 voice / streams, §9 settings). If it isn't run, the final report says so.
5. **The final report**, printed in the session: `PARITY.md`; `tools/perf/results/compare.md`; the checks of
   step 1 with their output; the self-test run; `docs/captures.md`'s table; the "Needs owner" list (§6).

**Sound in measurement runs (incident, 2026-11-29):** while the Electron voice hooks were being written, one
native `watch-2` run played the client's mute / deafen sound on the owner's headset (the native client plays
interface sounds natively, so Chromium's `--mute-audio` does nothing for it), and every voice engine in those
runs (both clients, the stream bot) opened the real microphone while muted. Since `e49fe914` the watch
scenarios load a null sink and route all playback and capture of the clients and the stream bot to it
(`tools/perf/linux/audio_streams.py`; removed on exit). Any new scenario that joins voice must do the same.
`dev.rs` has a bug the hooks work around: `--login` never types while a refused saved sign-in is booting.

### The checklist today

`PARITY.md` on the head (`b254150c`): **67 rows `done`, 27 `needs owner`, none `partial`** of 94 (10 / 1 / 83
after the first audit; 49 / 17 / 28 a day before).

**Landed on 2026-11-29** (each branch: one no-LTO test build, its self-test list once, failures fixed and rerun
by its agent, then four `cargo check` configurations on the stacked tree):
- **Accounts** (1.4, 1.5, 1.8, 1.9, 4.6 done): a copied install, own-profile sync, a signed-out device dropped
  by its community (8.6 s after the sign-out), logging out in voice and while streaming, a community's
  certificate pin with an unlisted throwaway community (`si-<hex>`; each run leaves one row and an invite that
  lapses after an hour at the test central).
- **People** (2.1, 2.2, 2.8 done): the avatar buttons through a fake FileChooser portal, popouts following a
  stream and a rename, nicknames in voice tiles, the focused stream label, the mini-player and the audit log.
- **Voice** (7.6, 7.9, 7.10 done; 7.4, 7.7, 7.8, 7.11 need the owner's ears, a channel that denies SPEAK, the
  GlobalShortcuts portal on KDE / GNOME): the device menus open above their buttons and scroll like Electron's.
- **Streams** (8.5 done; 8.1–8.4, 8.6, 8.7 need a real screen capture, the other vendors' codecs, two machines
  or Windows): STREAM gating on a throwaway channel (the @everyone role id is 1 on the stack), the fixture
  source grid, stream audio heard only while watched with its gain, mute, separate output and server-mute rules
  read from null sinks' monitors (headless step `stream-file-tone`), the app list of stream sound, the
  mini-player's drag and resize.
- **App / settings** (9.7–9.10, 9.12, 9.13 done): network caps, codecs, the windows' close and leave guards,
  window state, attention, join links; the release tests are 24 cases now.
- **Text chat** (6.7 still partial): `composer-echo-reconnect` was a **product bug**: an echo ask left
  unanswered by a drop or a re-authentication read as "not stored" and withdrew the send while the community
  was down; it is asked again once the connection is back (quirk 59: Electron withdraws there). 4:2:2 / 4:4:4
  video plays in software (swscale on the decoder thread, about 1 ms per 1080p picture; quirk 60; a 1080p30
  High 4:4:4 clip costs the whole client 33 % of a core against Electron's 41 %); RGB, alpha and 16-bit files
  are still refused, named by pixel format.
- **The main screens beside Electron's in all seven themes** (`docs/captures.md`, contact sheets in
  `docs/captures/`, the pairs and an `index.html` under `~/.cache/decibell-dev/captures/final/`,
  `tools/electron-captures/final-set.sh` rebuilds the set in about three minutes): 15 screens, every pair under
  2 % of pixels differing. Server Settings → Overview was brought closer after it (a dashed picture box drawn as
  an SVG outline, the description's gap, the console themes' owner select).

**The last combined verification** is step 2 above (`b254150c`, 2026-11-29); the one before was of `02c94377`
(2026-11-28): 747 unit tests, 22 of 22 release tests, 248 of 251 self-tests.

**How test builds are made** (four fat-LTO links at once sat on the memory ceiling for over half an hour):
`CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto
tools/heavy.sh cargo build --locked --release -p decibell-app -p decibell-model --features
decibell-app/dev-local,decibell-model/local-central --bin decibell --bin decibell-headless`, then
`tools/selftest.sh --bin target-nolto/release/decibell …`; the real release profile is built once, by
`tools/verify-tree.sh`, at the combined verification. Tests run in batches at the end of a slice, once each,
not after every row (owner, 2026-11-28). Quirk numbers used: 1–46, 48, 49, 59, 60, 71, 72.

**Core changes described and not made** (HANDOFF §5; each needs Electron's whole bar): `password_login` makes
the new connection usable before the login reply sets the token, so a request in that gap gets the session
dropped by central ("Connection closed" right after a sign-out and sign-in in one process); `decibell-audio`
runs `DefaultDeviceWatch::start` outside its `catch_unwind`; a stream start with codec 0 is announced as 0;
the threshold push isn't logged (7.4's last rule can't be read back).

**Trial accounts for the owner: `try1` and `try2`** (password as the stack's; members of Daily Gaming and
Design Lab). No test or agent uses them, and the owner doesn't use the shared accounts: on 2026-11-27 he tried
the client as `alice` and set up encryption there, after which every fresh sign-in as alice opened the unlock
prompt and `user-menu-moderation` failed on it. Alice's keys and backup were removed from the test central on
2026-11-28 with his OK (`e2ee_keys`, `e2ee_backups`, uid 1); **the old trial profiles
`~/.cache/decibell-dev/try-alice` / `try-bob` still hold alice's local identity and would publish it again if
used**. Tests that sign in as a shared account should not assume it has no keys. Each shared account also has
100 device rows on central (every fresh-profile sign-in is a device): harmless so far.

### Merged today (2026-11-27), each verified before or right after its push

The Windows batch's checkpoints 2–5 (the DirectWrite font-family fix, Go Live's source grid, every self-test
group running in CI with a fatal list, GPUI patch `0022`); auto-away by idle time on X11; packaging, auto-update,
crash reports and the ship flavour, and the release workflow's dry run (green on both platforms: the Windows
installer installs, runs and uninstalls on the runner); the cross-crate joins and the suite triage (171 of 172
self-tests through the wrapper on its branch); attachment playback's second pass (GPUI patches `0030`–`0032`, a
rebuilt FFmpeg prefix); the three-part parity audit; and round 1 of the audit's fixes for the app / settings
rows (the release profile **unwinds** now: `decibell-panic`), people / presence, text chat (uploads carry
Electron's media probe) and sign-in / accounts (the sign-in page takes typing). Server Settings → Members no
longer crashes when a member without roles comes under a resting pointer (`CONVENTIONS.md`: never switch
`display` by hover, press or focus).

### How work is run (every agent, every session)

- **Builds:** `tools/heavy.sh <command>` for a heavy build (any release build, `cargo test --workspace`, any
  build or test of `decibell-app`, `tools/win-check.sh`): three slots machine-wide, 8 jobs each.
  `tools/heavy.sh --light <command>` for everything else that compiles. Both run in one memory-capped systemd
  user slice (slowed above 18 GB, the largest build killed above 21 GB): a build killed by a signal there is
  rerun. Why: on 2026-11-26 some twenty `rustc` processes (25 GB) took the session down three times; swap here
  is zram and `/tmp` is tmpfs, so the machine has 31 GB, not 62. Large files go under `~/.cache/decibell-dev/`.
- **Disk:** a worktree's debug build grows to 50–60 GB (four check configurations, every target, the tests,
  incremental data), a no-LTO test build to 3–9 GB, and on 2026-12-04 the build output of the main checkout and
  ten worktrees had filled the owner's drive to 84 GB free of 928. So: when an agent has handed back and its
  branch is landed, delete its worktree's `gpui-client/target` and `crates/decibell-core/target` (keep
  `target-nolto` if the worktree will be reused soon), and its `~/.cache/decibell-dev/rustup-win/targets/<name>`;
  remove worktrees that have no further use (`git worktree remove`); don't build in the main checkout except
  for a release or the quiet run, and delete that output afterwards. All of it is reproducible; none of it is
  ever needed to resume.
- **The display at night.** When the owner's display sleeps (seen from 04:46 on 2026-12-04; the session is not
  locked), the desktop delivers no frames and every drawing self-test times out. A private off-screen
  compositor works instead: `setsid dbus-run-session -- kwin_wayland --virtual --no-lockscreen
  --no-global-shortcuts --socket wl-decibell-test --width 1920 --height 1080`, then
  `WAYLAND_DISPLAY=wl-decibell-test tools/selftest.sh …` (12 of 14 varied tests passed there at once; what
  calls `tools/winctl.sh` talks to the desktop's own KWin and fails). One was started that night by hand (its
  wrapper's pid in `~/.cache/decibell-dev/scratch/private-display/kwin.pid`: stop it by that pid's process
  group when nobody uses it); the hygiene agent is making it a mode of the wrapper (`--private-display`),
  which is then the default for agents: tests no longer appear on, or depend on, the owner's screen.
- **Self-tests:** only through `tools/selftest.sh <name>…` (`--bin <path>` for another build): one test window
  at a time on the machine, a fresh profile each, the lock taken per test. It reports a test that printed
  `SKIP:` or ended INCONCLUSIVE as such and fails the run (both used to count as passes). Anything else that
  opens a window takes the same lock: `flock --close ~/.cache/decibell-dev/selftest.lock <command>` (the
  release tests do). Don't edit `tools/selftest.sh` while a run of it is going: bash reads it as it runs.
- **Self-tests on a private display (agents: the default; set `DECIBELL_SELFTEST_DISPLAY=private` once, or pass
  `--private-display`).** The wrapper starts a compositor of the run's own (`kwin_wayland --virtual`: renders to
  memory, no outputs or input devices of the machine's, one 1920 × 1080 output at `DECIBELL_SELFTEST_SCALE`, a
  socket per run, no Xwayland), under a D-Bus daemon of its own that activates nothing (KWin alone on it) and with
  its XDG config / data / cache / state directories in the run's scratch, and stops it by its process group on
  every exit path. The tests' apps get its `WAYLAND_DISPLAY` and no `DISPLAY`, keep the session's D-Bus, and
  `tools/perf/winctl.sh` reaches the private KWin through `DECIBELL_KWIN_BUS` (its `unfocus` leaves no window
  focused when there is nothing else to focus). Why: on the owner's desktop the tests open windows on the screen
  he is using, his pointer and focus make the idle checks INCONCLUSIVE, and a sleeping or locked screen delivers
  no frames (every drawing test fails). A KWin started by hand without its own `XDG_CONFIG_HOME` writes its
  virtual output into `~/.config/kwinoutputconfig.json`: use the wrapper. The tests that need the desktop itself
  run on the real display even in that mode (`REAL_DISPLAY` in the script, each with its reason): the X11
  clipboard of the desktop's Xwayland (`content-copy-image`, `composer-paste-image`), X11 children at
  `GPUI_X11_SCALE_FACTOR` (`chat-geometry`, whose stored rows are made in a 900 × 460 window so that the screen
  holds it at scale 2: audit 2, L-9), the X11 hotkey listener (`settings-keybinds-record`), an X11 phase
  (`window-state`), a display faster than the private output's 60 Hz (`video-two`: a 120 fps stream), and KWin's
  demands-attention (`attention`: KWin gives an asking window the focus unless the focused window was used, a key
  or a button, more recently; the private compositor has no input devices, so no window there ever is: L-2).
  Moved to the private display by audit 2's last loose ends: `people-profile` and `invite-manage-live` took
  `WAYLAND_DISPLAY` away for the X11 clipboard and, with no X server there, GPUI ran headless and drew nothing
  (they keep Wayland where there is no X server: L-2); `avatar-letter-while-decoding` sampled one face per frame
  and missed the letter when two frames came between samples (it reads every render's now: L-8); `media-keys`
  assumed GPUI keeps the test's synthetic pointer across the fullscreen switch, but GPUI takes the platform's
  pointer there (`Window::bounds_changed`: on the desktop the real one, wherever it rests; on the private display
  none), and now checks the controls against that pointer (L-11). First whole run (2026-12-04, 318 tests, before the core's audio fixes landed): 306 passed,
  12 failed; of the 12, three were the audio defects the core then fixed (the voice group, 59 tests, passes on the
  private display since), two were the people tests' peer on the desktop's devices (fixed), one passed on a rerun,
  six pass only on the real display (now on the list). `DECIBELL_SELFTEST_SCALE=1.5` / `2` gives the private
  output that scale (`window-frame`, `kit-idle` pass there; maximised 2880 × 1620 / 3840 × 2160 device pixels):
  it could replace `chat-geometry`'s X11 children with Wayland ones on one private compositor per scale (GPUI's
  fractional scaling instead of `GPUI_X11_SCALE_FACTOR`); not done. The one-test-at-a-time lock holds in both modes (the stack's accounts and the
  sound server are shared). **The resource measurements stay on the real desktop**: `tools/perf` and the
  quiet-desktop run measure what the owner's machine does, compositor and GPU included.
- **The audio guard is the runner's** (`run_selftests`, since 2026-12-04): around every self-test, every audio
  stream of the test's process and of everything it starts must sit on a null sink one of them made
  (`decibell-selftest-<pid>…`) or record the stream-audio tap; one on any other device fails the test, whatever
  it checked itself. A test that plays or records makes its own sinks (`test_audio::NullSink`).
- **The Windows type-check** keeps one target directory per checkout (`tools/win-check.sh` picks it): a shared
  one let one tree run another's build script.
- **Landing an agent's commits:** `tools/land.sh pick wip/<name>` stacks them in `.worktrees/land`
  (`DECIBELL_LAND_TREE=<another worktree>` for a second stack while the first is being tested); on a conflict
  resolve and `tools/land.sh continue`. `tools/land.sh both <file>` keeps both sides (lists, struct fields);
  `tools/land-quirks.py` renumbers incoming rows of `docs/electron-quirks.md` (then fix the incoming commits'
  references to their old numbers, and drop a row that repeats one written in parallel);
  `tools/land-parity.py gpui-client/PARITY.md` merges checklist rows three ways (every row is one line: the
  incoming cells win where both changed a row, except the Windows cell, which stays HEAD's). Then the four
  `cargo check` configurations (`--workspace`; `-p decibell-app --features capture`; `--features dev-local`;
  `--no-default-features --features ship --release`; all `--all-targets`), `tools/verify-tree.sh <log>`, the
  self-tests the change touches, `git merge --ff-only` in the main tree, `tools/fetch-gpui.sh --force` when a
  patch came with it, push, and both workflows' results. Seams met today when two agents' work met: the same
  helper added twice with different shapes (a headless step, a settings change, quirk rows), a struct that
  gained a field (`LiveStream::enforced`, `Label`), test code that must be behind `cfg(feature = "dev")` for
  the ship flavour.
- **A "green" Windows check can hide a failure:** from the packaging merge until `1e5b2e1` the executable did
  not link on Windows and the job stayed green (the step that built it was allowed to fail). The job builds
  `decibell.exe` in a step of its own now and has a fatal list of self-test groups; still read the logs on
  `origin/ci/win-gpui-check-log`, not only the colour.
- Commit after each finished item; a worktree's `vendor/` is linked from the main tree and its
  `vendor/gpui-src` built by `tools/fetch-gpui.sh` (`--force` after taking new patches; then
  `cargo clean -p ffmpeg-sys-next` if the FFmpeg prefix changed).

### Open owner decisions (collect, don't wait on them)

macOS (Electron ships it, the native client has none); how Electron users move to the native client
(`PACKAGING.md` §11: the tag pattern `native-v<VER>`, the update signing key, the two AppImage tool hashes to
pin as repository variables, the project licence, the AUR name); **the unwinding release profile** (+9.9 MB of
install for the core's recovery from decoder / encoder / capture panics, no startup or memory cost measured:
kept; one line in `gpui-client/Cargo.toml` reverts it); **the Windows install is 99.6 MB** against a limit of a
quarter of Electron's Windows install, which nobody has measured (`tools\perf\windows\install-size.ps1`; 3.9 to
4.7 MB would go with a change to the core's `ffmpeg-next` features on Windows, described in `PACKAGING.md`
§9.5, not made: it needs Electron's bar on Windows); four core changes described and not made (the same:
`avdevice` / `avfilter`; `decibell-audio` runs `DefaultDeviceWatch::start` outside its `catch_unwind`; a stream
start with codec 0 is announced as 0; a central request sent between a password sign-in and its reply carries
no token, and central drops the session for it: §5's first item); the second-device half of the leave race (needs a server change); the
encoder's 10 s keyframe interval and 133 ms rate buffer; the quirks that are choices rather than constraints
(`docs/electron-quirks.md` #12, #13, #26–#36, #40–#49: among them a "Block" entry and the wider right-click
menu on a person, the mic test metering through the user's own processing, Network applying a typed value on
Esc, the greyed Go Live presets); a channel switch stops attachment playback (FEATURES says it survives,
Electron's code stops it); "7 Nov 2026" against Qt's "7 11 2026"; spellcheck and zoom (not built); the
listening and by-eye checks (§6); the Windows checks (`docs/windows-owner-checks.md` §3–§10); a real X11
session and the KDE Wayland auto-away check.

## 0. The goal and its rules (owner's brief, 2026-11-26)

Full feature parity with the Electron client, as a faster, leaner client: far less RAM, low CPU, GPU, wakeups,
startup time and install size; every design choice is judged by those.

- Branch `gpui-client` (from `qt-spike`); push only that branch. Never push to `main`, tag, release or deploy.
  No wire or server changes.
- GPUI pinned (`gpui-client/GPUI_PIN`); read its source, don't trust memory; other Zed crates are mostly GPL:
  never copy from them.
- Electron defines behaviour: read a feature's renderer code before porting it. Protocol, media and crypto stay
  in `crates/decibell-core`.
- Test against the local stack and test accounts only (`tools/dev/`), never the owner's account or the live
  servers (never launch `/opt/Decibell` with its default profile).
- Resources: `tools/perf/measure.sh`; Electron measured on this machine first; the Qt design's §3 ratios hold in
  every phase and the numbers are logged here (§4). No polling timers, no frames rendered at idle, no per-frame
  allocation or copy on hot paths. A feature that breaks a target isn't done.
- **RAM and the GPU driver** (owner, 2026-11-26): keep the GPU; the driver's own memory (~60 MB of any Vulkan
  process on NVIDIA) doesn't fail the RAM target. Report total private memory first; if it is over, report the
  driver's share (a minimal Vulkan window, same tool) beside it and judge the row on what is ours.
- **Media quality first** (owner, 2026-11-26): no audio popping, top-notch audio and video; never pause or
  restart audio streams or processing to save wakeups; anything that could change audible output needs the
  owner's listening test (CLAUDE.md, "Audio and video quality outrank resource savings").
- **Codecs on every vendor** (owner, 2026-11-26): hardware encode and decode on NVIDIA, AMD and Intel on both
  OSes, integrated GPUs with a hardware codec included; software (dav1d / FFmpeg decode, SVT-AV1 encode) only
  when no hardware path works. Design record §7.0.
- Linux is finished in this session; Windows code must compile (Windows Native Check on the branch); what only
  the owner can do goes in §6 and is not waited on.
- A parity row is done only when it was run, with a self-test where possible.

Done when, printed with real command output: `PARITY.md` with every FEATURES §1–§9 row "done" (with evidence)
or "needs owner" (with what to test); a table of this client against Electron for every §3 target (idle RAM
first); Electron's bar passing (renderer typecheck, `npx napi build`, `cargo test --lib`, Windows Native Check
on the branch), `cargo test` for `decibell-core` and this client, the client's self-tests; captures of the main
screens in all seven themes beside Electron's.

## 1. Status

| Phase | State |
|---|---|
| Decision recorded (CLAUDE.md, design record, pin) | done (2026-11-26) |
| Core split step 1 (move + event sink) | done `76b77c3`: Electron's bar on Linux (tsc 0 errors, napi build with `index.d.ts` / `index.js` byte-identical, 322 + 2 tests, smoke load) and Windows Native Check run 45797141001 green |
| Core split step 2 (typed `CoreEvent`) | on the branch `1930905` + `ebb65d2`: 85 variants, `to_json()` pinned byte-for-byte by a golden test recorded from the old path; Linux bar passed (tsc 0, napi build with `index.d.ts` / `index.js` unchanged, 327 + 2 tests, smoke); Windows Native Check run 45806591240 green (after `34f6527` fixed a Windows-only test) |
| Core split step 3 + 4 (commands → `decibell_core::api`, `lifecycle::init`, runtime handle `rt`) | done `a67554d` + `79b7eba`: 132 functions in 16 areas returning `CoreError`, structs defined once in core (optional `napi` feature), every async api fn awaitable from any executor; Linux bar passed (tsc 0, napi build with `index.js` identical and `index.d.ts` identical in content, 340 core tests, `smoke-load.cjs`, `smoke-stack.cjs` signing in against the local stack); Windows Native Check run 45808677484 green |
| Client state model, foundation (`crates/decibell-model`, `docs/model.md`) | done `7b45b47`: core handle (2-worker runtime), one-wake-per-burst pump (10,000 events from 8 threads = 5 wakes), router over all 85 events, stores for auth / users / navigation / servers / communities / roster / permissions / settings, `decibell-headless`; 65 tests incl. stack tests |
| Local test stack (`tools/dev/`) | done `e245c8f`: central 127.0.0.1:18080 + Daily Gaming / Rustaceans / Design Lab on 127.0.0.11–13, 9 test accounts, 10k-message `#general`; `tools/dev/README.md` |
| Linux measurement tools | done `5285180`: `tools/perf/measure.sh`, `startup.sh`, `winctl.sh`, `install-size.sh` (README has the Linux section) |
| Electron baseline on this machine (Linux) | runner being built (`tools/perf/electron-local.sh`, `scenarios.sh`); the full run needs a quiet machine |
| GPUI survey + hello-world numbers | done `75e9008`: `docs/gpui-notes.md`; decisions in the design record §5 |
| Video research + prototype (`docs/video-design.md`) | in progress |
| Theme generator + assets | done `e846392`: `crates/decibell-theme` (162 tokens × 7 themes, 12 scaled, scopes), `tools/gen-theme`, `tools/fetch-assets.mjs`, `docs/css-component-rules.md` |
| Skeleton (workspace, patched GPUI copy, static font faces, window frame, theme gallery, capture + self-test harness, perf markers, Windows check job) | done `b120b2f`; `CONVENTIONS.md`; self-tests `boot`, `idle-frames`, `window-frame`, `themes` pass on Wayland and XWayland |
| Component kit (in `decibell-ui`) + Electron capture harness (`tools/electron-captures/`) | done `d1c99c9`: `ScrollAnimator` / `ScrollArea` (11 wheel vectors within 0.005 px), buttons, forms, `Select`, overlays, `SettingsWindow`, `SaveBar`, identity bits, 153 icons; 56 capture pairs against the real React components differ in ≤ 1.08 % of pixels; self-tests `kit-*` |
| Text engine (`crates/decibell-text`, GPUI patches 0010 / 0011) | done `d1c99c9`: line breaks identical to Chromium on 21,389 / 21,391 fixture paragraphs (heights identical where breaks agree), letter-spacing, synthesised italics (skew 0.25), inline Twemoji (2,879 SVGs packed in 2.6 MB), rich bodies with code / math slots, selection contract, fallback fonts loaded lazily; cold layout 16.6 µs median, cached paint 0 allocations |
| State model, both halves integrated | done `8ebaa28`: 176 unit tests, 16 stack tests; signed in with `#general` open and 100 users watched: 19.6 MB private, 0.17 wakeups/s; Windows check run 45833447742 green |
| Text inputs (`decibell_text::input`: `InputState`, `TextInput`, `TextArea`; the kit's `TextField` is a working field) + GPUI patch 0012 (physical key codes on key events) | done `5d634f1` + `b374268`: Chromium's caret / word stops and undo steps (51 of 52 recorded cases identical), atoms, IME protocol, password, byte caps; hotkeys recorder and focused fallback on physical codes, tested under xkb `tr` / `de`; self-tests `input-*`, `hotkeys-layout` |
| Message list and rows (`crates/decibell-chat`) | done `1b192c8`: one element, exact row heights, anchored by coordinates (0 px on a history page: `chat-history`), sliced measuring, selection across rows, Chromium wheel scrolling; 185 fixture rows equal Electron's heights to 1/64 px in four themes (console themes: 4 day-opening rows off by 1/32 px); scroll at 280 Hz under load: p50 3.57 / p99 4.07 ms, 2 missed of 1,680 (Electron 14); slots for attachments, embeds, editor, composer |
| Chat content (attachments, link / invite embeds, image viewer, Transfers panel: `decibell-chat-content`) | merged (15 commits ending `d533496`): the picture pipeline (ThumbHash placeholder → decoded at the drawn size off the UI thread, byte-bounded caches, GIFs animate only while visible), attachment cards, embeds, invite cards, the viewer, Transfers; rows equal Electron's heights with content in place (`content-rows`); its ten `content-*` self-tests passed on its branch. Open: Copy image on Linux (GPUI patch, `wip/platform`), inline video / audio playback (`wip/media`) |
| Composer, emoji / GIF pickers, code / math panels, inline editor (`decibell-composer`) | merged (nine commits ending `9e98484`'s pick): typing costs one frame per key; picker opens in 42 ms and draws nothing at rest. Open with `wip/integrate-c`: the composer in the DM pane, send pacing under latency (`composer-burst`), type-to-focus at the root; `composer-typing-cost` needs GPUI patch 0014 (merged: re-run) |
| DMs, friends, profile popup / modal, custom status, user menu (`decibell-home`) | merged (five commits): its ten self-tests passed on its branch (49 / 49 in its full run). Open with `wip/integrate-c`: the owner's DM read rule (CLAUDE.md), one user menu with the voice entries, the emoji picker in the status dialog |
| Server Settings, Channel Settings, picture editor (`decibell-server-settings`, `decibell-picture-editor`) | merged (five commits ending `4fae600`'s pick): every tab, saves settling on the echo, the leave guard, the editor (EXIF upright); its eleven self-tests passed on its branch. Open: the avatar caller in Settings → Account (`PictureEvent::ChangeAvatar` → `PictureEditor`). Alt+↑ / Alt+↓ role reordering, keyboard access and the administration tests of PARITY §4–§5: `wip/fix-servers` (2026-11-27) |
| Channel header + message search (`decibell-search`) | merged (ten commits ending `c90684e`'s pick): header with the E2EE badge, search box with chips / suggestions / date picker, results panel with Jump; the grammar equals the renderer's TypeScript on 108 cases; 9 of its 11 self-tests passed on its branch (`search-typing-cost` needs patch 0014: re-run; `search-idle` is sensitive to the shared stack) |
| Servers: browse / join, invites, server menu, channel create / reorder, welcome banner (`decibell-servers`) | merged (eleven commits ending `34df720`): browse grid, join by link / code / address, the deep-link join dialog (`decibell_servers::open_invite_link(url, cx)`), invites and invite-friends (the friend list never goes to a community), create dialog, drag reorder with the Sync / Keep / Cancel prompt, welcome banner through the chat pane's welcome slot; its nine self-tests passed on its branch. Open with `wip/integrate-d`: the shell's menu and leave confirm in the chrome palette |
| Platform: Copy image on Linux and the keyring label (GPUI patches from 0015), dev builds off the real profile, single instance, `decibell://` arguments, `--hotkey=`, attention, taskbar progress, window state (`decibell-platform`) | in progress, worktree `.worktrees/platform` (`wip/platform`) |
| Media playback of attachments (`decibell-media`, timed streams in `decibell-video`, `decibell-chat-content/src/playback.rs`) | first pass merged (seven commits ending `aee6dce`): engine with A/V sync to the audio clock (0.14 ms max over 60 s), every audio transition ramped with sample-exact tests, cards at rest cost nothing, H.264 / HEVC / AV1 on the GPU, VP8 / VP9 in software; `media-*` self-tests passed on its branch. **Second pass in `wip/media2`**: rotation metadata (phone videos draw sideways today), 10-bit, VP9 on the GPU, the missing control pieces and last-frame poster, the sealed-channel live test, 12 MB retained after a 1080p60 clip, the Electron comparison, captures |
| Core audio: interface sounds, the mic test outside voice, device changes without polling, the click audit's fixes | in progress, worktree `.worktrees/core-audio` (`wip/core-audio`) |
| Conversations joined (DM read rule, composer in DMs, one user menu, pacing, type-to-focus, regional sweep, headless `register` / `login-as`) | merged (nine commits ending `269a573`'s pick): the owner's DM read rule with `dm-read-rules` (four cases) passing on its branch; `MessageList` tells `AtBottom`; send pacing spends its token when the send returns (`composer-burst` in a debug build); KaTeX italic faces marked (formulas drew slanted); one midnight timer per list re-labels. Open with `wip/integrate-d`: type-to-focus against the root that holds focus and bare-key hotkeys |
| Cross-crate joins and the self-test suite as one run (`wip/integrate-d`): type-to-compose vs hotkeys, `render-cost`, the avatar editor in Settings → Account, kit layering inside modals, the shell's menus in the chrome palette, legacy refusal rows, the regional sweep of every crate, two clean full self-test runs | in progress, worktree `.worktrees/integrate-d` |
| Regional formats (`decibell_model::regional`: dates, times of day and counts follow the system's settings; English words) | done `1d2e9e1` (owner decision 2026-11-26 in CLAUDE.md): chat stamps, day dividers, member counts, ban expiry; 42 stamp cases equal the renderer's under en-US; self-test `regional` reads the drawn labels under four environments; Windows path compiled only. **Sweep each crate that merges later** with the grep in CONVENTIONS "Regional formats" |
| Video crate (`crates/decibell-video`, GPUI patches 0005 / 0006, `tools/build-ffmpeg.sh`, `tools/streamgen/`) | done `a7d5232`: Vulkan Video decode of H.264 / HEVC / AV1 on GPUI's device, software fallback, device-loss recovery, `VideoView`; self-tests `video-hw`, `video-idle`, `video-two`, `video-sw`, `video-recover`, `video-switch`; numbers in §4 "Stream playback". Not yet wired into the app's registry / boot on the branch (the lines are in the main tree's working files with the shell work) |
| Video, part 2: NVDEC and VA-API hardware fallbacks, decoder order and failure handling, a capability probe that really decodes, retained frames in the renderer (GPUI patch 0007) | done `7266df6`..`825cb99`: Vulkan Video, then NVDEC on NVIDIA / VA-API elsewhere, then software; `DECIBELL_VIDEO_DECODER` forces one; all three hardware decoders ran here for H.264 / HEVC / AV1 and match software decode pixel for pixel; 17 self-tests passed one at a time on the merged tree (load 4–11). AMD / Intel unrun: `docs/video-owner-checks.md`. Open: the probe is not called by the app yet, queue depth under a starved decoder thread, both with `wip/integrate-b` |
| Core: voice / media plane without polling | done `344068e`..`5840094` (Electron's bar passed on the merged tree: 419 core tests; Windows check run 45855500083 green): UDP receive loops block instead of polling at 1 ms, the video receive thread exists only while a stream is watched or sent, a talking peer allocates nothing per packet (PCM sample-identical in tests), `FrameBuf` keeps FFmpeg's padding, system idle as an event on Wayland. **No audio stream or processing is paused** (owner rule). In a voice channel alone and muted: 1,380 → 766 wakeups/s; what remains is the device clock and the 5 ms audio tick |
| Encoder quality (NVENC HEVC bitrate undershoot, per-codec tuning, colour signalling) | done on the branch (six commits ending `ea92ab8`): a first pass for NVENC (HEVC 88 → 99 % of target, text +5–8 dB), no held frames (68 → 3.4 ms call-to-packet at 720p30), H.264 without filler, AV1 on target, a 10 s keyframe interval on every backend, a complete colour description; quality bench + stream contract tests; core tests 436 passed. Windows code compiled only; AMF / Quick Sync / VAAPI quality unrun (`crates/decibell-core/tools/verify-encoders.md`, Quality) |
| Encoders on every vendor + software fallback (core) | done `4784c37`..`2e8bd1b`: backends NVENC / AMF / Quick Sync / VAAPI / software (SVT-AV1) behind a probe that really encodes, fallthrough at stream start, `DECIBELL_ENCODER` override, harness; ran here: NVENC (3 codecs) and software. **The software fallback is in the client's build** (`12c9115`, Windows `8a2a302`): `tools/build-ffmpeg.sh` builds SVT-AV1 4.2.0 into `vendor/ffmpeg` (rebuilt and swapped in on this machine; `scale_vaapi` too), `crates/decibell-app/build.rs` refuses an FFmpeg without `libsvtav1` and the software decoders, self-test `encoder-software` and `decibell-headless dump codecs` show it (`DECIBELL_ENCODER=software` → AV1 on `software`); Windows: vcpkg overlay ports `tools/vcpkg-overlay` (the pinned FFmpeg 8.0.1 + upstream's `svt-av1` feature + FFmpeg's own `libsvtav1.c` fix for SVT-AV1 4.x, SVT-AV1 4.2.0), installed by the Windows job's `gpui-client` step, **never built on Windows yet** (the first CI run is the check; checked on Linux: 8.0.1 + the fix + 4.2.0 passes the core's software tests); VAAPI / Quick Sync / AMF compile-checked with one-command owner checks (`crates/decibell-core/tools/verify-encoders.md`); Electron's bar passed (403 core tests) and Windows check run 45845969044 green; design `docs/superpowers/specs/2026-11-26-encoders-every-vendor-design.md` |
| Shell (`decibell-common`, `decibell-shell`, app boot with core + model) | done `f4ac4fe`: sign-in / register pages, server bar, channel sidebar with voice rosters, user panel, member list, friends frame, pane / overlay / menu registration (CONVENTIONS "Shell"); self-tests `shell-signin`, `-navigate`, `-members`, `-idle`, `-signout`, `-no-keyring`; captures within 0.3–1.2 % of Electron's; numbers in §4 "Shell". Left: channel drag-to-reorder, panes of the other features |
| Voice view, stream watching, mini-player, Go Live, calls (`decibell-voice`) + the stream bot for measurements | done (eight commits ending `044123b`, + `63515a7`): stage, tiles, focus / theater / fullscreen, dock, mini-player, Go Live with presets and the probed encoders, call ring and stage (`Slot::DmCallStage`), the app's video glue (frames, keyframe requests, frame-sink interest); `tools/perf/streambot.sh`, scenarios `watch-1` / `watch-2`; all `voice-*` and `call-ring` self-tests pass on the merged tree. Open with `wip/integrate-b`: the stall state, cursor hiding in fullscreen, two-stream measurement (needs a second keyed streamer on the stack), nested cached views |
| Settings window (all tabs) + rename, change-password and passphrase dialogs (`decibell-settings`) | done (nine commits ending `ff7c600`) and integrated: real text fields (the kit's `TextField` `Dialog` / `Compact` looks), the kit's button variants, the recorder on physical codes (German / Turkish layouts record the key pressed) and labels from the layout (GPUI patch 0040), the focused hotkey fallback in the app's root, regional formats, `actions::auth::log_out`, the attachment caps from the model, the mic test outside voice, the avatar editor, the updater; self-tests `settings-*`, `kit-confirm`, `hotkeys-focused`, `keybind-labels-layout`; captures within 0.13–2.4 % of Electron's (dialogs 0.23–0.70 %). Network has no draft or save bar since `wip/fix-app` (as the renderer) |
| Core follow-ups | done `2774316` (pooled frame buffers: 0 allocations per received video frame with the pool on, measured; Electron 1–2 instead of 4–8), `3ac2ebc` (`net::tls::exact_connector`), `502be85` (no `aws-lc-rs`), `9f0117e` (zbus runtime as a feature: `zbus-tokio` default for the addon, `zbus-async-io` for this client); Linux bar passed on the merged tree (tsc 0, napi build unchanged, 361 core tests, both smokes); Windows check running |
| Code highlighting (`crates/decibell-highlight`) | done `b636cb4`: highlight.js's engine + the renderer's 26 grammars, 0 mismatches against lowlight over 138,117 cases; +527 KB of binary; vendored patched `regress` (step budget) |
| Rich-text grammar (`crates/decibell-richtext`) | done `497ab53`: 0 mismatches against the renderer over 120,570 committed + 1.6M stress cases |
| Math (`crates/decibell-tex`) | done `aa0a020`: KaTeX 0.18.4 ported; markup byte-identical on 5,070 / 5,072 formulas, glyphs within 0.05 px of Chromium; +1.1 MB binary |
| Attachments (`crates/decibell-attachments`), link previews + GIF search (`crates/decibell-unfurl`) | done `08412dc`, `d835d32` (vectors from the real TS; stack tests) |
| Wheel / key scrolling spec | done `0777f91`: `docs/wheel-scroll.md` (120 px per notch, ease-in-out bezier, cc's duration + retarget rules, 11 vectors) |
| Stream playback: design + prototype | done `8c990eb`: `docs/video-design.md`, `patches/0001-gpui-external-surfaces.patch`; the real crate (`decibell-video`) not started |
| Stream playback (`crates/decibell-video`) | built, tested and measured on Linux (2026-11-26): Vulkan Video on GPUI's device, software fallback, `VideoHub` / `VideoView`, device-loss recovery, patches `0005` + `0006`, `tools/build-ffmpeg.sh`, `tools/streamgen/`; six self-tests (`video-*`); numbers in §4. Wired to the model and the voice view since (the row "Stream playback, joined to the voice view" below). Windows: D3D11VA + software backend and GPUI patch `0020` written, not run on a GPU (§1c, `docs/video-design.md` §8) |
| Stream playback, joined to the voice view (`wip/integrate-b`) | done on Linux / NVIDIA (2026-11-26): the capability probe runs after the first frame and is what the client advertises, uses and shows (Settings → Codecs names each codec's decoder and what was given up); encoder caps with backend, label and limits in the model, one loader; the decoder queue holds 100 ms of frames (a deliberate difference from Electron: `docs/electron-quirks.md` #14); "Reconnecting…" over a stalled stream without a timer; the cursor hidden in fullscreen (GPUI patch `0013`); clean cached views nested in a dirty one are replayed (GPUI patch `0014`); decoder threads stopped before the process exits; `perf5` on the local stack for two-stream measurements. Self-tests `video-starve`, `video-stall`, `voice-stall`, `render-cost`; numbers in §4 "Stream playback in the app". AMD / Intel and Windows unrun (§6) |
| Attachment playback (`crates/decibell-media`, `decibell-chat-content/src/playback.rs`; `wip/media`) | built and tested on Linux / NVIDIA (2026-11-26), **not heard by anyone** (§6): video and audio attachments play in their cards; the engine demuxes through a custom AVIO over `MediaReader`, decodes video on `decibell-video`'s decoders as a timed stream (Vulkan Video here; VP8 / VP9 in software) and audio into its own output stream on the default device, synced to the audio clock, every transition a 10 ms ramp. `tools/build-ffmpeg.sh` gained the demuxers and decoders of the codec matrix (**`vendor/ffmpeg` was rebuilt and swapped; the old prefix is `vendor/ffmpeg.old`; every target directory needs `cargo clean -p ffmpeg-sys-next`**). Tests: 21 matrix files, sync, seek, pops, allocations, sealed reader; self-tests `media-idle`, `media-video-play`, `media-audio-play`, `media-persist` (fixture, memory sources) and `media-live` (a clip uploaded to the local stack's `#off-topic` as `perf2`, played from the attachment service's range reader, deleted again). Design, the renderer's rules and the list of what is missing: `docs/media-design.md`; numbers in §4 "Attachment playback". Not run: a sealed attachment against the stack, the Electron comparison, captures, AMD / Intel, Windows (§5) |
| Attachment playback, second pass (`wip/media2`, 2026-11-27) | built and tested on Linux / NVIDIA, **not heard or looked at by anyone** (§6): rotation (the display matrix, turned in the surface's draw: GPUI patch `0030`), 10-bit HEVC / AV1 / VP9 (16-bit planes, patch `0031`; Vulkan Video and software) with PQ / HLG brought to the SDR target in the shader, VP9 on the GPU (Vulkan Video, NVDEC; VA-API and D3D11VA written), the cards' fade / thumbs / fullscreen download / audio keys / error line and retry, the after-played poster (the last picture's slot kept: `Still`, patch `0032`), playback stopped by a DM conversation change, attachment sound on the device Settings → Audio says with a pop-free move while playing, the allocator trimmed at a player's end. Self-tests `media-rotation`, `media-10bit`, `media-vp9-hw`, `media-output-device`, `media-poster`, `media-sealed`, `media-memory`, `media-keys`; `tools/perf` scenarios `media-play-h264` / `media-play-vp9` for both clients. **This worktree has an FFmpeg prefix of its own** (`vendor/ffmpeg`, with the VP9 hwaccels); the shared one is rebuilt by `tools/build-ffmpeg.sh` when this merges (then `cargo clean -p ffmpeg-sys-next` everywhere); until then VP9 plays in software there. Not done: the captures against Electron pages (§5) |
| Chat (list, rich text, selection, composer, wheel) | not started |
| Sign-in, servers, channels, DMs + E2EE, voice + MLS | not started |
| Remaining parity rows | not started |
| Desktop integration (`crates/decibell-platform`, GPUI patches `0015`–`0019`; branch `wip/platform`) | done on Linux (2026-11-26), Windows written for real and compiled only, every job of Electron's main process accounted for in §1b: one instance per profile (a second start hands its `decibell://` link or `--hotkey` over in ~20 ms and exits), links as the pending invite before sign-in, `--hotkey` from a second start, the taskbar flash on an incoming call (not under DND), launcher progress, the upload quit guard and paused downloads at quit, window state, sleep / lock → Away, Copy image on Wayland and X11 (patch `0015`), the keyring label `Decibell` (`0016`), development builds off the shipped profile. Self-tests `content-copy-image`, `single-instance`, `deep-link-arg`, `hotkey-cli`, `attention`, `taskbar-progress`, `keyring-label`, `window-state`, `profile-guard` (results: §4 "Desktop integration"). Windows: §5 "Windows batch". By hand: §6 |
| Packaging, auto-update, crash reports (`crates/decibell-release`, `packaging/`, `.github/workflows/gpui-release.yml`, `aur/decibell-native-bin`; merged `ba96e9e`: on the merged tree the ship binary is 80.4 MB, `check-ship.sh` passes and refuses the development binary, 14 of 14 release tests pass) | done on Linux (2026-11-26), Windows compiled (type-checked with `tools/win-check.sh`) and checked by the release workflow's dry run: the **ship build** (`--no-default-features --features ship`: no screens, self-tests, fixtures, probes or `DECIBELL_CENTRAL`; `packaging/check-ship.sh`), one version from `electron-client/package.json`, tarball / AppImage / `.deb` / AUR recipe, the NSIS installer (per user, the `decibell://` keys, DLLs found by walking the imports, the shortcut's AppUserModelID), the executable's icon / version / manifest, `THIRD_PARTY_LICENSES.md` with the LGPL answer, the updater (signed fixed-channel feed, SHA-512, resume, trial start + rollback) and crash reports (scrubbed Sentry envelopes, native crash records). Everything in `PACKAGING.md`; the owner's list in its §11 |

## 1a. Worktrees in use (check `git worktree list`; merge or remove each when its work reports)

Parallel work that touches shared code runs in its own git worktree under `.worktrees/`, each on a `wip/*`
branch that is **never pushed**; finished work is cherry-picked or fast-forwarded onto `gpui-client` after it
is verified in a clean checkout (the branch head must always build: the Windows job checks it with `--locked`).
GPUI client worktrees need `gpui-client/vendor/{zed,ffmpeg}` linked from the main tree and their own
`vendor/gpui-src` (`tools/fetch-gpui.sh`); core worktrees need `electron-client/native/vendor`,
`electron-client/node_modules`, `electron-client/native/node_modules` and the generated `twemoji-data.json`
linked (all git-excluded through `.git/info/exclude`).

| Worktree / branch | Work |
|---|---|
| `.worktrees/land` / `wip/land` | the architect's landing tree, driven by `tools/land.sh` (pick an agent's commits, resolve, four `cargo check` configurations, then fast-forward the main tree); reset to the head before each pick |
| `.worktrees/r2-chat` / `wip/r2-chat-d` | landed (text chat's slices, GPUI patches `0042`, `0051`): removable; `wip/r2-chat`, `wip/r2-chat-b` are superseded WIP history |
| `.worktrees/r2-voice`, `.worktrees/perf` / `wip/flaky`, `wip/perf-watch` | landed (the flaky-test fixes; the Electron voice hooks and `scenarios.sh compare`): removable. `.worktrees/perf` links `gpui-client/target`, `gpui-client/vendor` and `tools/perf/results` to the main tree's: remove the worktree, never follow the links |
| `.worktrees/r2-app`, `r2-signin`, `r2-people` / `wip/r2-app-b`, `wip/r2-signin`, `wip/r2-people` | landed: removable |
| `.worktrees/captures` / `wip/visual-fixes` | landed (the seven-theme capture set, Server Settings → Overview's fixes); holds a built capture binary: removable |
| `.worktrees/land4`, `.worktrees/windows` / `wip/land4`, `wip/windows` | landed long ago: removable |

`git cherry refs/heads/gpui-client <branch>` marks a few landed commits with `+` (a pick that merged around a
neighbour's lines has another patch id): check by content before believing work is missing.

When landing work whose files overlap other agents' uncommitted edits in the main tree: build the commit in a
clean worktree, then move the branch with `git update-ref refs/heads/gpui-client <new> <old> && git reset -q`
(a mixed reset: it never touches working files).

## 1b. What Electron's main process did, and who has it here

Every job of `electron-client/electron/main/*.ts` and the preload, with where this client has it (2026-11-26, the
platform work; "this work" = `crates/decibell-platform`, the GPUI patches `0015`–`0019`, the hooks listed in
CONVENTIONS "Platform").

| Main process (file) | What it did | Here | State / owner |
|---|---|---|---|
| `index.ts` `requestSingleInstanceLock`, `second-instance` | one instance per user-data dir; a second start restores and focuses the window and forwards its link | `decibell_platform::instance` (a lock per profile; a Unix socket / a named pipe on Windows, served by a thread blocked in `accept` / `ConnectNamedPipe`), `apply`: the window comes forward (Wayland: with the second start's `XDG_ACTIVATION_TOKEN`, patch `0018`; Windows: `AllowSetForegroundWindow` from the second start) | this work |
| `index.ts` + `hotkeys.ts` `parseHotkeyArg`, `injectHotkey("cli")` | `decibell --hotkey=<action>[:down/:up]` acts in the running instance without focusing it; with nothing running it exits | `launch::parse_hotkey`, `apply` → `actions::hotkeys::inject_cli`; boot exits 0 with a message when nothing runs. Works on Windows too, where it isn't needed (press actions are `RegisterHotKey` in the core) | this work |
| `index.ts` `setAsDefaultProtocolClient("decibell")` at every start | registers (and re-points) the URL handler | `assets/linux/decibell.desktop` (`MimeType=x-scheme-handler/decibell`), installed by the packages; the app never registers or re-points anything (Electron's re-pointing is a bug: §4) | done (`PACKAGING.md` §2, §3): Linux packages' desktop entry; Windows: the installer's `HKCU\Software\Classes\decibell` |
| `index.ts` `isValidDeepLink`, `pendingDeepLinks`, `deep_link_received` | validated links buffered until the renderer listens; before sign-in kept as the pending invite | `launch::is_valid_deep_link`; `apply` → `actions::servers::open_invite_link` → `ServersStore::pending_invite` (kept until the main layout shows it) | this work; the join dialog: `decibell-servers` (its `join` overlay already reads `pending_invite`) |
| `index.ts` `open-url` (macOS) | links on macOS | — | no macOS target |
| `index.ts` `LIBVA_DRIVER_NAME` / `NVD_BACKEND` for NVIDIA | Chromium's VA-API on NVIDIA | the video crate probes its decoders itself | video (done) |
| `index.ts` Chromium switches (HEVC, VA-API, Ozone, ANGLE, sandboxes, logging) | Chromium's configuration | — | no Chromium |
| `index.ts` `loadSentryBootConfig`, `sentry.ts` | crash reports, install id | `decibell_release::crash` (gates, install id, panic hook, native crash records, scrubbed envelopes) started by `decibell-app/src/crash.rs` | done (`PACKAGING.md` §7) |
| `index.ts` `registerCustomSchemes`, `protocol.ts` | `decibell-attachment:` / `decibell-file:` for the renderer | — (the attachments crate fetches; files are read directly) | done |
| `index.ts` `createWindow` | 1280 × 800, at least 800 × 600, frameless, dark background, icon, shown when ready | `decibell-app/src/window.rs` (size, minimum, our title bar, app id, the X11 icon `_NET_WM_ICON` from the 64 px PNG) + `window_state` (the last size, place where allowed, maximised); Windows: the icon, version and manifest resources (`build/winres.rs`) and the AppUserModelID | done |
| `index.ts` `dumpGpuInfo` | GPU diagnostics in the log | the video crate's probe | video (done) |
| `index.ts` `kickoffInitialCheck`, `update.ts`, `ipc.ts` update handlers, `openReleasePage` | auto-update | `decibell_release::{update, feed, apply}` + `decibell-app/src/updater.rs` (About's hooks, the chip's `RestartToUpdate`, the one-shot first check) | done (`PACKAGING.md` §6) |
| `index.ts` `stopOrphanedShare` | stop a native share a reloaded / crashed renderer left running | — (one process) | — |
| `window.ts` `hardenNavigation` | no navigation, `window.open` → the browser (https only), no `<webview>`, back / forward swallowed | — (no web content); embeds open through `decibell_unfurl::links::external_link_target`, but **message links** call `cx.open_url(url)` directly with no scheme check or length cap (`decibell-chat/src/pane.rs:166`, `decibell-home/src/dm/conversation.rs:291`): safe today only because autolinks are http(s) or invites (parity audit C §6) | chat / home: route them through `external_link_target` (not done) |
| `index.ts` `capture:listSources` / `setNextSource`, `setDisplayMediaRequestHandler` | the Windows source grid, the portal on Linux | the core's capture, Go Live | voice / core |
| `index.ts` `setCertificateVerifyProc`, `certificate-error` | community certificate pins for attachment HTTPS | the attachments crate's pinned TLS | done |
| `index.ts` `sweepStale` (5 min) | file-registry GC | — (no registry) | — |
| `mediaServer.ts` | loopback HTTP for `<video>` / `<audio>` | — (the player reads directly) | player (another crate) |
| `index.ts` `before-quit` | ask about uploads, pause downloads, stop the update check, shut the addon down (3 s), exit | `quit_guard` (asks, `on_app_quit` pauses downloads through `DownloadControl::pause_all_for_quit`; the updater's Restart asks through `QuitGuard::quit_app` since `wip/fix-app`), `boot.rs` (core shutdown, 3 s) | this work + done |
| `index.ts` `window-all-closed`, `activate` (macOS) | quit with the last window | GPUI `QuitMode::Default` | done |
| `window.ts` window controls (minimise, maximise, toggle, close, `isMaximized`, `setTitle`, `setFullscreen`), `attachWindowEvents` | the title bar's buttons and state | `decibell_ui::TitleBar`, `Root`, the voice view's fullscreen | done; the close button now goes through `decibell_ui::request_window_close` (the quit guard) |
| `window.ts` `setTransferProgress` → `setProgressBar` | launcher / taskbar progress of the transfers | `progress` (Linux `com.canonical.Unity.LauncherEntry`, Windows `ITaskbarList3`) | this work |
| `window.ts` `flash` → `flashFrame`, dock bounce | attention on an incoming call (not in DND) | `attention` + patch `0017` (Wayland) | this work |
| `window.ts` `close` → `confirmLosingUploads` | closing with uploads in flight asks | `quit_guard` | this work |
| `clipboard.ts` `copyAttachment`, `writeImage`, `writeText` | copy a picture (as PNG) / a link | `decibell-chat-content/src/actions.rs` + patches `0015` (Linux pictures) and `0019` (Windows `CF_DIB`) | this work (pictures); text: done |
| `dialog.ts` open / save | file pickers (with filters; a save name made unique in Downloads) | `cx.prompt_for_paths` (composer, pictures), `cx.prompt_for_new_path` (downloads); the picture pickers pass `PICTURE_ACCEPT`'s types (`decibell_picture_editor::picture_filters`, GPUI patch 0041: the portal's filters, Windows' `SetFileTypes`) | composer / chat-content / app (done) |
| `fs.ts`, `fileRegistry.ts`, `writeApproval.ts`, `noStore.ts` | the renderer's file access, sandboxed | — (native code reads and writes itself) | — |
| `netFetch.ts`, `attachment*.ts`, `downloadPacer.ts`, `downloads.ts` | attachment fetch / crypto / downloads / caps | `decibell-attachments`, chat-content's Transfers | done |
| `linkPreview.ts`, `publicNet.ts`, `gifs.ts` | link previews, GIF search | `decibell-unfurl`, composer | done |
| `hotkeys.ts` macOS accelerators | press actions on macOS | — | no macOS target |
| `hotkeys.ts` `desktop`, `openMouseSettings`, `launchCommand` | the Keybinds tab's desktop help | `decibell-settings` (keybinds tab) | done |
| `idle.ts` `getSystemIdleState` | auto-away readings | `decibell_platform::idle::source(model, cx)`, by the display server GPUI runs on: Wayland / GNOME the core's `system_idle`; **X11** (and XWayland when started with `WAYLAND_DISPLAY` empty) the X server's `IDLETIME` counter through two SYNC alarms on a connection of its own (`idle/x11.rs`: one thread blocked in `wait_for_event`, woken only when the threshold is reached and at the next input, existing only while auto-away is on; MIT-SCREEN-SAVER `QueryInfo` per reading on a server without SYNC `IDLETIME`; nothing selects input events); Windows `GetLastInputInfo` (exact idle time) | this work (X11 checked in a private Xvfb, `idle-x11`; a real X11 session: §6) |
| `idle.ts` `lock-screen` / `unlock-screen` / `suspend` / `resume` | Away at once on lock / sleep | `session` (sleep / wake: GPUI's logind and `WM_POWERBROADCAST` hooks; lock: `ActiveChanged` of `org.freedesktop.ScreenSaver` / `org.gnome.ScreenSaver` on Linux, `WM_WTSSESSION_CHANGE` on Windows) → `AutoAway::set_locked` | this work |
| `e2eeLocalKey.ts` `safeStorage` | the at-rest key in the OS keychain | `decibell_model::local_key::KeychainKey` (GPUI credentials) + patch `0016` (our label) | done + this work |
| `addon.ts` | load / init / buses / shutdown of the addon | `decibell-model` | done |
| preload `webUtils.getPathForFile` | dropped files' paths | GPUI's `ExternalPaths` | composer (done) |
| Chromium's spellchecker (squiggles in the composer; the renderer has no suggestion menu) | spelling | **not built, not small**: a checker (Hunspell / Nuspell dictionaries per language, shipped or the system's: there is no OS spelling service on Linux), the editor's wavy underline per misspelt range, re-checked as typed off the UI thread; suggestions would need a context menu the renderer never had | listed |
| Chromium's page zoom (the default menu's Ctrl + = / − / 0, if it reaches a frameless window: unverified) | zoom the whole UI | **not built, not small**: the theme already scales text and rows (`Theme::set_scale`, Settings → Appearance); a zoom would scale every token, icon, image box and the chat list's measured heights (`ChatStyle`), with the key bindings and a saved factor | listed |
| tray, autostart, power-save blocker, notifications | — | — | Electron had none (`FEATURES.md` §10) |
| the default application menu (no `Menu.setApplicationMenu`): Ctrl+R reload, Ctrl+Shift+I devtools, F11 full screen, Ctrl+W / Ctrl+Q, zoom | Chromium's accelerators, if they reach the frameless window (unverified on Electron) | — (reload and devtools have no meaning here; zoom is the row above) | **no owner**: unverified in Electron; if the owner wants F11 / Ctrl+Q, they are key bindings in `decibell-app` (small) |
| preload's stream-frame routing (`streamFrameSubsByUser`) | the encoded frames of a watched stream to its player | `decibell-app/src/video.rs` (`HubSink`: the core's receive thread straight into the hub) | video (done) |
| `addon.ts` `session_token_updated` → attachment targets | a renewed community token reaches the attachment requests | `decibell-model/src/events/chat.rs` (the token update → the attachment service's targets) | model (done) |
## 1c. Windows (the Windows batch, 2026-11-26)

The Windows half is written on Linux, where none of it can run. Three levels of evidence, in rising order; say
which one a claim rests on:

1. **Type-checked on Linux for `x86_64-pc-windows-msvc`**: `tools/win-check.sh` (the whole workspace with tests,
   `crates/decibell-core` and the patched `gpui_windows`, against the real `windows` crate; `--shaders` also
   compiles GPUI's HLSL with Wine's compiler). Run it before every push that touches `cfg(windows)` code: it
   answers in a minute what the workflow answers in half an hour.
2. **Compiled and partly run by the Windows Native Check** (`gpui-client` job, log branch
   `ci/win-gpui-check-log`): `cargo-check.log`; `shaders.log` (fxc, through a release check of gpui_windows);
   `unit-tests.log` (the crates without the core); `selftests.log` (the self-tests that need no server and no
   hardware codec, in a real window on the runner's WARP device); `idle.log` (`tools/perf/windows/row.ps1`
   against the built client). The run steps never fail the job.
3. **Run by the owner on real hardware**: `docs/windows-owner-checks.md`, in order. Nothing is at this level yet.

| Piece | Written | Level |
|---|---|---|
| Stream video: GPUI patch `0020` (surfaces in the Direct3D 11 renderer), `crates/decibell-video/src/windows/` (D3D11VA → software, slots, probe, device removal) | yes (`docs/video-design.md` §8) | 1; 2 pending the first run (`video-probe` on WARP covers software decode, upload, read-back and the surface draw; **hardware decode needs a GPU: owner**) |
| Idle: GPUI patch `0021` (the vsync thread parks; it and the main thread woke at the refresh rate at rest) | yes (`patches/README.md` §0021) | 1; 2 pending (`idle.log`'s thread table); the touchpad-gesture exception is the owner's to feel |
| Title bar: the client's caption buttons are the system's on Windows (snap layouts, restore) | yes (`decibell-ui/src/titlebar.rs`) | 1; owner |
| Measuring: `tools/perf/windows/row.ps1`, `install-size.ps1`, `-ProcessId` for `measure.ps1` / `threads.ps1`, the perf event (`--perf` on Windows) | yes (`tools/perf/README.md`) | 2 pending |
| Go Live: the screen / window grid with stills (`decibell-voice/src/sources/`, the dialog's "What to share") | yes: lists active displays (`screen:<EnumDisplayDevices index>:0`, the id the core resolves) and shareable windows (`window:<HWND>:0`; Chromium's filter), GDI stills and icons on a background thread, every 5 s while the dialog is open and never otherwise. The grid itself is platform-neutral and was looked at on Linux with `DECIBELL_GO_LIVE_SOURCES=fixture` (debug build, `--screen go-live`) | 1 for the Windows half; owner (checks §6) |
| Stream-audio app picker | nothing to write: the dialog calls the core's `list_stream_audio_apps` with the picked source on every platform, and the core's WASAPI list answers on Windows | owner (checks §6) |
| Fonts: the wide families renamed "Decibell Sans Plus" / "Max" (DirectWrite read "SemiExpanded" / "Expanded" as a stretch, so those families did not exist there: found by `boot` on the runner) | yes (`tools/gen-fonts.py`) | Linux `boot` passes; 2 pending |
| Auto-away, lock, single instance, attention, taskbar progress, window state, clipboard DIB, keyring name | the platform work (`crates/decibell-platform`, patches `0015`–`0019`) | owner (checks §7) |
| Executable identity (no console in the ship build, icon, AUMID) | the packaging work | — |

What the first run that executed anything showed (45900404424, WARP runner): fxc compiles the surface shader;
`boot` opens a window on a real Direct3D 11.1 device with patch `0020`'s pipeline (first frame 784 ms, debug
build); with patch `0021` the gallery at rest reads 0 context switches / s and 0 frames over 20 s
(`row.ps1`, 22.6 MB private working set); 290 unit tests pass, 2 failed and are fixed (a Linux expectation in
`decibell-text`, a 2 s deadline against Windows' slow refused connect in `decibell-unfurl`). Only `boot` ran of
the self-tests (the step stopped at its failure: fixed), so `video-probe` and the rest are still to be read.

**Which self-tests the Windows runner executes** (run 46016294369: 48 result lines said PASS and 1 FAIL, of which
3 were skips printed as passes; 304 unit tests passed; at rest 27 MB private working set, 0 wakeups / s, 0 / 0
frames). From that run on the harness prints `SKIP` for a test that said it could not run, on every platform,
and the job's summary counts PASS / FAIL / SKIP / INCONCLUSIVE separately.

- *Fatal* (the workflow's `fatal` list: a group that fails twice in a row fails the job, as does a link
  failure): `boot`, `idle-frames`, `themes`, `window-frame`, `video-probe`, the seven `kit-*`, the seven
  `input-*` of the first group, `input-clipboard`, `input-password`, the seven `chat-*`, `chat-scroll-spec`,
  `hotkeys-focused`, `hotkeys-layout`, `join-status-picker`, `join-dm-composer`, `picture-editor`,
  `server-settings-narrow`, `server-settings-idle`, `content-scroll-fixture`, `content-rows`, `profile-guard`,
  `single-instance`, `deep-link-arg`, `hotkey-cli`, `render-cost`, `encoder-software`. (The four groups that
  failed in run 45998066577 have passed once since, not twice; they are fatal with the list's one retry.)
- *Allowed*: `window-state` (saving the size, reopening at it, saving and reopening maximised all work on
  Windows; restoring through `Window::zoom_window` did not, because GPUI's Windows `zoom` only maximised: GPUI
  patch `0022`, not yet run; the off-screen placement phase has not been reached there yet), and `attention`,
  `taskbar-progress`, `keyring-label`, which say SKIP on the runner by design (the stack, Linux's launcher
  entry and Secret Service).
- `server-settings-idle` on the runner draws one frame in its first 5 s window after Overview opens and none
  in the second; on Linux (release and debug) its first window is clean. What the frame is was not found: the
  test only counts frames. The test's definition stands as "an undisturbed quiet window among up to three,
  every failed try logged"; something that keeps drawing fails every try.
- *Cannot run there*: everything that signs in (the local stack is Linux servers): the owner's sitting is
  checks §10, by PARITY section. `regional` (glibc locales, by design), `idle-x11`, `video-nvdec`,
  `video-vaapi`, `video-fastpath` are Linux only.
- *Could run with some work*: the stream tests (`video-hw`, `-sw`, `-idle`, `-two`, `-switch`, `-order`,
  `-recover`, `-starve`, `-stall`) need `vendor/streams` (made with NVENC on Linux, not in the repository): a
  small software-encoded set generated in the job would play real streams through the software path there.

**What only the owner can settle on Windows** is `docs/windows-owner-checks.md`, all of it on a real machine:
§3 hardware decode per GPU vendor and the picture's colours; §4 and §9 the numbers against Electron and the
touchpad check for patch `0021`; §5 the title bar (caption buttons, snap layouts, restore); §6 Go Live's grid
against real monitors, windows and a fullscreen game, and stream sound per app; §7 the desktop services
(single instance, `decibell://`, attention, taskbar progress, window state, lock and auto-away, Copy image,
the keyring entry); §8 fonts, emoji, IME, regional formats, hotkeys, files, devices, DPI, calls; §10 the
signed-in self-tests from WSL2's stack, by PARITY section, with their by-hand steps.

GPUI patches `0030`–`0032` (orientation, bit depth and transfer, the kept last frame) extended patch `0020`'s
Direct3D path; read against it on 2026-11-27: the constant buffer still packs as HLSL packs it (160 bytes: the
two new floats and a `float2` pad fill one register), the turned texture coordinates and the swapped footprint
are right for a picture that is the top-left part of its texture, a deep picture never reaches the Direct3D
slots (the uploader narrows it to 8 bits and resets the colour description's depth; D3D11VA refuses anything
but NV12), and a kept last frame holds its slot's views alive as on Linux. Nothing found wrong; none of it has
drawn on Windows yet (no test there turns a picture or plays HDR).

Rules that came out of it:
- `decibell-video` names the renderer's surface types through `crate::surface` and splits on `cfg(vk)` (Linux),
  `cfg(d3d)` (Windows), `cfg(gpu)` (either), all set by its `build.rs`. A new decoder is a `DecodeBackend`
  variant with `built_here()`.
- A client crate that needs the Direct3D device or any type shared with GPUI uses `gpui_windows::windows`
  (the re-export), never its own `windows` version.
- gpui_windows' immediate context is shared between threads: hold `D3d11Devices::lock_context()` around any
  sequence of context calls made off the main thread.

## 2. Building and running

Everything below runs from `gpui-client/`. How code here is written: `CONVENTIONS.md`.

**Prerequisites** (Linux): Rust ≥ 1.100 (GPUI uses `cfg_select!`), git, a C toolchain, the development files
GPUI's Linux backends link (`libxcb`, `libxkbcommon`, `libxkbcommon-x11`, Wayland client) and a Vulkan driver.
Nothing is installed system-wide by the tools here. Windows: Rust stable (MSVC) and Git for Windows; a release
build also needs the Windows SDK's `fxc.exe` (`docs/gpui-notes.md` §11.1). Regenerating fonts needs a Python 3
with fontTools (`tools/gen-fonts.sh` finds or creates one); refetching assets needs Node ≥ 18.

```sh
tools/fetch-gpui.sh                     # once after cloning, and whenever GPUI_PIN or patches/ change
cargo build --release -p decibell-app   # → target/release/decibell (about 3 min clean, fat LTO)
cargo build -p decibell-app             # debug: our crates unoptimised, dependencies at opt-level 1
```

- **GPUI source**: `vendor/zed` is the pristine clone at `GPUI_PIN` (fetched by the script if missing),
  `vendor/gpui-src` a git worktree of it with `patches/*.patch` applied in order; cargo builds GPUI from there
  (`[workspace.dependencies]` in `Cargo.toml`). The script is a no-op while the pin and patches are unchanged
  and refuses to throw away edits that are in no patch. What each patch does and how to write one:
  `patches/README.md`. `Cargo.lock` started as Zed's own, so GPUI's dependencies are at the versions Zed ships.
- **FFmpeg**: the client links one static, LGPL FFmpeg 8.1 for decode (`crates/decibell-video`) and encode
  (`crates/decibell-core`), from `vendor/ffmpeg`; `.cargo/config.toml` points pkg-config at it.
  `tools/build-ffmpeg.sh` builds it (no sudo; under 2 minutes with 8 jobs; a no-op when the prefix is current):
  it fetches FFmpeg 8.1.3, dav1d 1.5.3, SVT-AV1 4.2.0, nasm, nv-codec-headers and the Vulkan headers, each
  checked against a pinned SHA-256, and fails if the configured tree is not LGPL-2.1+ or lacks a component the
  client opens by name. It needs a C / C++ toolchain, make, cmake, curl, python3, ninja and the libva + libdrm
  headers. In it: the hardware decoders (Vulkan, NVDEC, VAAPI hwaccels) and the software ones (H.264, HEVC,
  dav1d for AV1); the NVENC and VAAPI encoders with `scale_vaapi` (the VAAPI encoders' GPU conversion), and
  **SVT-AV1, the software encoder** of a machine without a working hardware one; licence files in
  `vendor/ffmpeg/share/licenses` (SVT-AV1: BSD-3-Clause-Clear + the AOM patent licence; a release adds them to
  `THIRD_PARTY_LICENSES.md`). The prefix is 79 MB (69 MB before SVT-AV1); the stripped release `decibell`
  grows by 9.5 MB (53.7 → 63.1 MB, measured 2026-11-26: `.text` +8.3 MB, SVT-AV1's encoder kernels) and links
  no new shared library. `crates/decibell-app/build.rs` refuses to build against an FFmpeg without `libsvtav1`
  and the software decoders; `decibell --selftest encoder-software` checks the binary itself (SVT-AV1 encodes
  through the stream's encoder, a requested key frame comes, the video crate's software path decodes every
  frame back). A prefix built before the script existed has no stamp and is rebuilt on the first run. Test
  streams for the video tests: `tools/streamgen/make-streams.sh` (needs NVENC) → `vendor/streams`.
- **Replacing `vendor/ffmpeg`** (worktrees link it, and their builds may be running): build beside it,
  `tools/build-ffmpeg.sh --stage vendor/ffmpeg.new` (the stage's pkg-config files already name
  `vendor/ffmpeg`), check it, then `mv vendor/ffmpeg vendor/ffmpeg.old && mv vendor/ffmpeg.new vendor/ffmpeg`.
  **A target directory that linked the old prefix keeps it**: ffmpeg-sys-next bundles the static libraries
  into its rlib and its build script does not re-run when they change, so run `cargo clean -p ffmpeg-sys-next`
  in each target directory (`build.rs` reads the new prefix and passes while the binary still holds the old
  one; `--selftest encoder-software` / `decibell-headless dump codecs` tell).
- **FFmpeg on Windows** is vcpkg's, at CI's pin, with **the client's overlay ports**
  (`tools/vcpkg-overlay`: an `ffmpeg` 8.0.1 port with an `svt-av1` feature, an `svt-av1` 4.2.0 port, and the
  pinned `dav1d` 1.5.3 port plus dav1d's own fix for Visual Studio 2026 (`a34e0685`: MSVC 19.5x rejects the
  undefined `__has_include_next` in its atomics shim; first seen in run 45864663165); what
  differs from upstream: `crates/decibell-core/tools/ffmpeg-encoders.md`, Windows). In its own vcpkg tree,
  not the Electron addon's: one tree holds one FFmpeg, and the addon's build copies only the FFmpeg DLLs, so an
  FFmpeg that needs `SvtAv1Enc.dll` / `dav1d.dll` would not load there. The binary cache is shared, so ports
  both trees use are built once. From PowerShell, in the checkout:
  ```powershell
  git clone https://github.com/microsoft/vcpkg C:\dev\vcpkg-gpui
  git -C C:\dev\vcpkg-gpui checkout e5a1490e1409d175932ef6014519e9ae149ddb7c
  C:\dev\vcpkg-gpui\bootstrap-vcpkg.bat -disableMetrics
  C:\dev\vcpkg-gpui\vcpkg.exe install "ffmpeg[nvcodec,amf,qsv,dav1d,svt-av1]:x64-windows" `
      "--overlay-ports=$PWD\gpui-client\tools\vcpkg-overlay"
  # every dev shell for the GPUI client:
  $env:VCPKG_ROOT = "C:\dev\vcpkg-gpui"                                  # ffmpeg-sys-next and build.rs read it
  $env:Path = "C:\dev\vcpkg-gpui\installed\x64-windows\bin;$env:Path"   # the DLLs, to run decibell / tests
  $env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"                             # audiopus_sys's libopus vs CMake 4
  ```
  The Windows Native Check's `gpui-client` job installs the same line. After a change to the overlay:
  `vcpkg.exe remove ffmpeg svt-av1 --recurse`, then the `install` line again (classic mode does not rebuild an
  installed port whose recipe changed). Not yet run on Windows: the first CI run is the check.
- **Never build the shipped binary with `--features capture` or `--all-features`**: that feature turns on
  GPUI's test platform. `cargo build --workspace` is fine (the capture tool is skipped without its feature).
- **The shipped binary is the `ship` flavour**: `cargo build --release -p decibell-app --no-default-features
  --features ship` (no screens, self-tests, fixtures, test hooks or `DECIBELL_CENTRAL`; the default
  `dev` feature has them). Packages, the release workflow and the updater: `PACKAGING.md`.

**Run**

```sh
target/release/decibell [--theme <id>] [--screen <name>] [--perf] [decibell://invite/<code>] [--hotkey=<action>]
```

Without `--screen` / `--selftest` this is the app: the state model and the core start (profile:
`$DECIBELL_USER_DATA_DIR`, else `~/.config/decibell` in a shipped build and **`~/.cache/decibell-dev/gpui-default`
in a development build** (`dev-local` or debug; `decibell_model::core::development_profile_dir`), which also refuses
`~/.config/decibell` when `DECIBELL_USER_DATA_DIR` names it (exit 2); the at-rest key in the keychain, in a file of the
profile for development builds), the window shows the sign-in page or, with a saved sign-in, the main layout
(`decibell-shell`). One instance per profile: a second start hands its `decibell://` link or `--hotkey` to the running
one and exits (`decibell-platform`; CONVENTIONS "Platform"). **A build without `dev-local` talks to the live
central**: for the local test stack build `--features dev-local` (honours `DECIBELL_CENTRAL`, adds `--login`; never
ship it) and use your own profile:

```sh
cargo build --release -p decibell-app --features dev-local
eval "$(../tools/dev/local-stack.sh client-env)"            # DECIBELL_CENTRAL=127.0.0.1:18080
DECIBELL_USER_DATA_DIR=/tmp/p DECIBELL_DEV_PASSWORD=decibell-test-1 target/release/decibell --login perf1
```

`--login <account>` (dev-local only) signs in without typing (the sign-in page itself takes typing:
`auth-typed`): refused unless `DECIBELL_CENTRAL` is loopback and the account is in the stack's `accounts.json`.
dev-local builds also print `decibell: signed-in <name>` / `connected <community>` on stdout
and read commands from the pipe `DECIBELL_DEV_CONTROL` names (`home`, `channel <community>\t<channel>`,
`minimize`, `quit`): what `tools/perf/clients/gpui.sh` drives.

`--theme`: nocturne (default), matinee, graphite, graphite-light, console, console-light, console-split;
it wins over the saved appearance for that run. F8 / Shift-F8 step through them while the window is open
(development builds only: the step isn't saved, and the shipped build must let F8 be bound).
`--screen <name>` shows one registered screen (`--screen list`; the shell's are `auth`, `auth-register`,
`main-server`, `main-home`, drawn from a fixture without a core); `--selftest` runs in the token gallery's
window. The session's display is used: Wayland if `WAYLAND_DISPLAY` is set, else X11 (`WAYLAND_DISPLAY=
target/release/decibell` forces XWayland).

`--perf` (or `DECIBELL_PERF=1`) prints on stderr `decibell: first-frame <ms> ms since start
monotonic_ns=<ns>` when the first frame reached the screen and `decibell: frames drawn=<n> presented=<n>` at
exit and on `SIGUSR1`. The counters are always compiled in (`decibell_harness::perf`,
`patches/0002-gpui-frame-counters.patch`); they cost two atomic increments per frame and no timer.

**Check**

```sh
cargo test --workspace                           # unit tests (font matching, tokens, registry, args, …)
cargo clippy --workspace --all-targets
target/release/decibell --selftest all           # the app's self-tests, in its real window; exit code 0 / 1
WAYLAND_DISPLAY= target/release/decibell --selftest idle-frames     # the same under XWayland
tools/gen-fonts.sh --check                       # the static fonts match what the generator produces
tools/gen-theme/check.sh                         # the theme tokens match globals.css
```

Self-tests (`--selftest list`; one name, several separated by commas, or `all`) drive the real app on the
real platform: `boot` (first frame, every bundled font face resolves to itself), `idle-frames` (0 frames
drawn or presented and a sleeping main thread over 5 s; `DECIBELL_SELFTEST_IDLE_SECS` changes the window),
`window-frame` (maximise and restore: the client-side margin goes and comes back), `themes` (each theme
switch costs exactly one frame). They open a visible window for about 12 s and maximise it once: GPUI cannot
create a hidden window on Linux. Keep the pointer off it; a hover is a frame (the idle test retries twice
before failing).

The shell's self-tests (`shell-signin`, `shell-navigate`, `shell-members`, `shell-idle`, `shell-signout`,
`shell-no-keyring`) need a `dev-local` binary and the local stack (`tools/dev/local-stack.sh up`; they skip,
saying so, when it is down, and refuse a non-loopback `DECIBELL_CENTRAL`). Each starts the app again as a
child — `decibell --check <name> --login perf1` with a temporary profile and `DECIBELL_TEST_PROBES=1` — and
relays its log; `shell-no-keyring` runs it twice on a private session bus with no Secret Service.
`shell-idle` moves the focus with `tools/perf/winctl.sh` (KDE) and retries a measurement that another window,
the pointer or a core event from another client of the shared stack disturbed.

**Capture** (no window, no display server needed; Linux only)

```sh
cargo run -p decibell-app --features capture --bin decibell-capture -- \
    --screen gallery --all-themes --out-dir target/captures      # <dir>/<screen>-<theme>.png
cargo run -p decibell-app --features capture --bin decibell-capture -- \
    --screen gallery --theme console --size 1024x700 --scale 2 --out /tmp/console@2x.png
```

`--size` is the window's visible size in logical px (default 1280x800); the PNG is 20 px larger each way at
scale 1: it includes the transparent margin a client-decorated window draws its shadow in (black in the PNG).
Only the bundled fonts are loaded, so the same arguments give the same picture on any machine with a Vulkan
or GL driver.

**Measure** (`tools/perf/README.md`, Linux section)

```sh
# Always a profile of its own: without one the app starts the core on the default profile (2026-11-26: a
# measurement like this created ~/.config/decibell; development builds now default to ~/.cache/decibell-dev/).
export DECIBELL_USER_DATA_DIR=$(mktemp -d)
../tools/perf/startup.sh --runs 5 --ready-marker 'first-frame .* monotonic_ns=(?P<ns>\d+)' -- \
    target/release/decibell --perf
target/release/decibell & ../tools/perf/winctl.sh unfocus $!
../tools/perf/measure.sh --pid $! --settle 20 --duration 60 --label "gpui skeleton idle"
```

**Where things are**

| Path | What |
|---|---|
| `Cargo.toml` | The workspace: members, the one GPUI definition, Zed's `[patch.crates-io]`, profiles (`release`: opt 3, fat LTO, 1 codegen unit, abort, strip; `release-s`: the same at `opt-level = "s"`) |
| `GPUI_PIN`, `patches/`, `tools/fetch-gpui.sh` | The pin, the patches against it, the script that builds `vendor/gpui-src` |
| `crates/decibell-theme` | Tokens generated from `globals.css` (`tools/gen-theme/`) |
| `crates/decibell-harness` | `Screen`, `SelfTest`, `TestCx`, `perf` |
| `crates/decibell-ui` | `Theme` global, fonts, `Label`, `Icon`, `window_frame`, `TitleBar`, embedded assets, the gallery screen |
| `crates/decibell-app` | `main.rs` → `args` → `boot` → `window` + `root`; `registry` (every screen and self-test); `selftests`; `bin/capture.rs` |
| `assets/fonts/static/`, `tools/gen-fonts.{sh,py}` | The static font faces GPUI loads, cut from the variable fonts in `assets/fonts/` |
| `assets/icons/` | SVG icons, embedded by `decibell-ui`'s build script |
| `.github/workflows/win-native-check.yml` (job `gpui-client`) | `cargo check` of this workspace on Windows; log on the `ci/win-gpui-check-log` branch |

### Test runs and the owner's desktop (2026-11-26)

- **The keyring.** Until `5d8e124` every run of the app with a throwaway profile stored its at-rest key in the
  desktop keyring (606 items in one afternoon, labelled `zed-github-account` by GPUI; the owner had them removed).
  A development build (`dev-local` or debug) now keeps the key in `<profile>/dev-local.key`
  (`decibell_model::local_key::FileKey`); only `DECIBELL_DEV_KEYCHAIN=real` reaches the keychain, and only the
  no-keyring self-test sets it, on its private bus. Never start the headless client with `--keychain` on the
  session bus. The label itself is fixed by a GPUI patch in `wip/platform`.
- **The local central's per-address limits.** 10 sign-ups per address, one more every 2 minutes
  (`src/server/abuse_limits.hpp`), likewise sign-in attempts and connections. A development build therefore
  connects to a loopback server from a loopback address of its own, one per process (`9b15e5a`, the core's
  `net/connection.rs`; `DECIBELL_DEV_SHARED_SOURCE` turns it off), as central's own test harness does.
- **Always pass `DECIBELL_USER_DATA_DIR`** to anything that starts the core: one run without it created the real
  profile directory `~/.config/decibell` (removed; `wip/platform` moves a development build's default profile
  under `~/.cache/decibell-dev/`).
- **Shared accounts and channels.** The voice self-tests use perf3 / perf4 and "Lounge"; the stream bots use perf4 /
  perf5 (perf5 was added by `tools/dev/local-stack.sh top-up`: "Daily Gaming" has 299 members now, which
  `shell-members` must not hard-code). Two runs at once interfere: rerun alone before believing a failure.
- **Focus and the pointer.** Test windows open on the owner's desktop: idle, hover and focus tests fail when another
  window takes the focus or the real pointer rests over the test window. Running the self-tests inside a private
  headless compositor (`dbus-run-session` + `kwin_wayland --virtual`, tried twice) hung without output and left
  the nested compositor holding the output pipe; if tried again, write output to a file, start it with `setsid`
  and stop it by PID. The final runs are to be taken with no other agent running.
- **The clipboard** was overwritten once by a test (a PNG); tests that write it must save and restore it.

### Self-tests need the headless client built beside the app

Several self-tests (`voice-*`, `call-ring`, the DM and settings tests with a second participant) start
`target/release/decibell-headless` as the other client. Build it whenever the model changes:
`cargo build --release -p decibell-model --features local-central --bin decibell-headless`. A stale one fails
those tests after a 60 s wait with "the peer never printed MARK ready" (seen 2026-11-26 after the voice merge).
A self-test that unlocks the E2EE identity must wait for the passphrase dialog (the settings crate's overlay)
to close before it clicks anything: the dialog takes every click while it is open and for its 300 ms fade.

## 3. Architecture notes and gotchas

- **Fonts as Chromium draws them** (found by the theme work, checked against the renderer's font files): Inter
  is used at **optical size 14 at every size** (the renderer imports fontsource's wght-only cut, so `opsz` never
  follows the font size; the bundled TTF has `opsz` 14–32 and must be held at 14). The OpenType features
  `cv11` / `ss01` / `ss03` named in the CSS **do nothing** in the renderer (its subset fonts lack them): leave
  them off. Mona Sans's default instance is weight 200: always pass a weight. Server tiles use Mona Sans at
  `wdth` 112.5, the wordmark at 125. JetBrains Mono ships as four static files (400 / 500 / 600 / 700). The
  renderer loads no italic face: italics are synthesised.
- **The local stack** moves the servers' hard-coded ports with an `LD_PRELOAD` shim (`tools/dev/bindshim.c`),
  so the server code is untouched. The community e2e suite wants 0.0.0.0:8082–8085: run it with the stack down
  or in its own network namespace (`tools/dev/README.md`).
- **Regional formats** (owner, 2026-11-26): dates, times of day and counts follow the system's regional
  settings with the app's English words, never en-US or the UI language as in Electron:
  `decibell_model::regional` (CONVENTIONS "Regional formats"). C / POSIX is no preference (7 Nov 2026,
  14:32, Monday first, no grouping); glibc's `en_US` zero-pads (11/07/2026) where Electron's ICU writes
  11/7/2026. Captures and the `chat-rows` comparison pin en-US (`Regional::pin`; Electron through `run.sh`'s
  `LC_ALL=en_US.UTF-8`: its `Intl` follows LC_ALL / LC_MESSAGES / LANG, never `--lang` or LC_TIME).
- **What is on screen, from an element's state** (the image cache, audit 2 D-25 / A-6, 2026-12-04): GPUI carries an
  element's state (`Window::with_element_state`) from frame to frame exactly while the element is drawn,
  rendered or replayed from a cached view, and drops it at the end of the first frame drawn without it
  (`Frame::finish`, then `next_frame.clear()`). `BoundedImageCache` keeps a `Use` there per element and picture:
  a picture with a `Use` is on screen (its atlas tile may be in the scene being presented) and is never freed.
  Recency or a view's own bookkeeping can't tell this: a cached pane's replay calls no `load`. A `Use` dropped
  inside `Window::draw` has no `App`: it schedules work through an `AsyncApp` spawn. No GPUI patch was needed.
- **Tab with nothing focused reaches no handler**: actions dispatch from the focused element up, and with no
  focus only from the root view's node. The app's root holds a focus handle (out of the tab order); a test
  window without one (the kit's) must focus something first, or Tab does nothing (`kit-toast-input`).
- **A client build reaches the live central unless** it is a debug build or has the `local-central` feature
  **and** `DECIBELL_CENTRAL=host:port` is set (a value without `:port` falls back silently). Check the address
  before typing a password.

- **Learned in text chat's round 2** (rows 5.4, 6.1–6.16; was `docs/wip-r2-chat.md`):
  - *An unanswered question is not an answer*: a history request is abandoned (answered with nothing) when its
    connection authenticates again, so "no reply" after a drop says nothing about what the server holds; the echo
    watchdogs ask again when the resync epoch moved (quirk #59).
  - *Dropping a community connection in a test, without root*: shut this process's own socket through
    `/proc/self/fd` and `/proc/self/net/tcp` (`TcpStream::from_raw_fd`, `shutdown`, `into_raw_fd`); the core
    reconnects after 0.5–1.5 s (`composer-echo-reconnect`).
  - *A fixture test's child app draws the fixture shell in its main window*: seed a screen's state into it
    (`transfers::screens::seed`) and press probes there; let an entrance finish before pressing.
    `transfers::DesktopSink` and `decibell_ui::ExternalOpener` record opens and links instead of handing them out.
  - *A probe after its element's text in a block `div` is drawn one line low* (an absolute child without offsets
    takes its static position): put it first, or in a flex container.
  - *A cache keyed on the item alone outlives a theme change* (the image viewer's wash was): key per-item bitmaps
    made from theme values on the theme too.
  - *A player says only "This video can't be decoded on this device"*: why the hub gave a decoder up is in the
    stream's stats and events; test reasons in the hub's units (`Scripted`), not through a player.
  - *A failed upload alone never shows its row*: with nothing else to send, the bubble goes in the same update
    (Electron's too); `composer-upload-refused` sends a small file beside the refused one, uploads capped.
  - *Pairing one element of a long page*: Chromium places rows at fractional y, the GPUI list on whole pixels;
    crop the element from both and count at the best offset within ±5 px. `_content.tsx` reports the media cards'
    boxes and line heights. The playing card's page (`content-media-playing`) plays a real clip through the
    harness's loopback media server, as the app does (Chromium refuses media from a custom scheme).
  - *`tabular-nums`*: Electron sets it in 56 places; `Engine::tabular` makes the face (the image viewer and the
    media cards use it). The rest (message times, member counts, transfer sizes, the call timer…) are their rows'
    to check against captures.
  - *Perf on a new clip*: `tools/perf/media-clips.sh` makes it; `GPUI_BIN=<target-nolto>/release/decibell
    TMPDIR=<scratch> tools/perf/scenarios.sh <client> media-play-<clip>` under the self-test lock and a `heavy.sh`
    slot.

## 4. Measurements (this machine: i7-12700K, RTX 4080, CachyOS / KDE Plasma Wayland, 2560×1440 at 280 Hz)

_The Electron baseline and each phase's numbers against the targets go here._

| Target | Electron 0.9.4 (Linux, this machine; **provisional**: the 30 s quick run of 2026-11-26 under load) | Target for this client | This client |
|---|---|---|---|
| Idle private memory, `#general` (10k) open, visible, unfocused | 341.7 MB (private dirty 253.4, PSS 476.7, RSS 947.1); minimized 335.6; Home 315.3 | ≤ 1/3: **≤ 114 MB** | — |
| Idle CPU, same | **14.5 %** of a core visible (the active server tile's glow animates: 276 frames/s); 0.54 % minimized; 0.49 % Home | ≤ 1/10: ≤ 1.45 % visible, ≤ 0.05 % with nothing animating | — |
| Idle wakeups, own threads | 4,292 / s visible; 4 / s minimized (+ ~210 / s from NVIDIA's unnamed GL threads either way) | ≤ 30 / s | — |
| Frames at idle | 276 / s visible; 0 minimized | 0 while nothing on screen changes | — |
| Startup to a visible window (warm, saved sign-in) | 671 ms (settled 1,178 ms) | ≤ 1/3: **≤ 224 ms** | — |
| Install size | 417.0 MB on disk (`/opt/Decibell`, 80 files) | ≤ 1/4: **≤ 104 MB** | — |
| Watching 2 streams | _pending (needs the stream bot)_ | CPU ≤ 1/3, GPU ≤ Electron, no frame lost beyond the source's | — |
| Scrolling the 10k channel, 1000 px/s | frame interval p50 3.60 / p99 3.70 ms, 14 missed vsyncs of 1,680 at 280 Hz | every frame in the refresh interval; 0 px on a history page | — |

Electron runs as an X11 client under XWayland here (as the shipped launcher starts it), packaged with
`electron-builder --linux dir` from the checkout with the `local-central` addon, on an isolated profile and a
private session bus (`tools/perf/electron-local.sh`). Take the real baseline on a quiet machine:
`tools/dev/local-stack.sh up && tools/perf/scenarios.sh electron all` (~24 min) → `tools/perf/results/electron-baseline.md`.

**The ship build** (2026-11-27, `PACKAGING.md` §9: the `ship` flavour of this client at base `9605d9f`, stripped,
outside a package, at the sign-in page): install **77.1 MB** (Electron 417.0; **87.6 MB** on the branch head's ship
build, unwinding and the merges since: `PACKAGING.md` §9.4; Windows 99.6 MB, §9.5), first frame **159 ms**, idle
**70.1 MB** private (30.9 dirty, PSS 87.3), 0.012 % of a core, **0 own wakeups / s**, **0 frames / s** at rest; no
network at all without a saved sign-in. Size levers measured there (the ship flavour −7.0 MB, packed relocations
−2.6 MB, opt-level `s` −22 MB but the list's paint ~1.75×, thin LTO +17.5 MB): the release profile is unchanged.

**Electron findings from the baseline work** (for `main`; nothing here was changed in the client):
- The active server tile's breathing glow (`ActiveTileGlow`, an infinite opacity animation) makes the whole
  client composite at the display's refresh rate whenever the window is visible: ~15 % of a core and ~4,300
  wakeups/s at 280 Hz on Linux, where Chromium under XWayland can't tell the window is covered. (On Windows
  Chromium stops drawing covered windows, which is how the Windows baseline read 0.58 %.)
- `--password-store=basic` (or any Linux machine without a keyring) leaves the client unable to sign in:
  `e2eeLocalKey: null` is refused by napi (see §5).
- The app re-points the `decibell://` handler at `decibell-electron-client.desktop` on every start.

**The skeleton** (`decibell` showing the theme gallery; release build, window unfocused, 20 s settle + 60 s;
startup = median of 5 warm runs; other builds were running, so startup is an upper bound):

| | Wayland | XWayland |
|---|---|---|
| Launch → window visible / first frame | 222 ms / 225 ms | 137 ms / 210 ms |
| Private memory (private dirty / PSS / RSS) | 78.0 MB (28.7 / 81.7 / 114.7) | 81.9 MB (29.0 / 85.7 / 118.7) |
| CPU, % of a core | 0.005 | 0.005 |
| Main-thread wakeups / s; frames at idle | 0.00; 0 | 0.00; 0 |
| GPU memory; threads | 57 MB; 33 | 58 MB; 34 |

- Where the 78 MB goes: NVIDIA's Vulkan driver ~37 MB, the binary's own pages 17.9 MB (file-backed, clean), heap
  17.9 MB, other anonymous 3.3 MB. The driver's `[vkps] Update` thread wakes 4.0/s and one unnamed driver
  thread 0.5/s; ours: 0.
- Patches' effect: `0003` (Vulkan before GL) −20 MB private, −30 ms startup; `0004` (X11 refresh timer parks)
  main-thread wakeups 280/s → 0 under XWayland.
- Binary 23.5 MB stripped at `opt-level = 3` (18.2 MB, −3.3 MB memory, +10 ms startup at `"s"`: profile
  `release-s`; decided once hot paths exist to measure).
**Core + model alone** (`decibell-headless`, release, signed in as a test account with Daily Gaming connected and
its 298-member roster loaded, 20 s settle + 60 s): **14.2 MB private** (2.6 dirty; PSS 14.2, RSS 17.0), CPU
0.0004 % of a core, **0.17 wakeups/s** for the whole process (10 in 60 s, all on one runtime worker: the
connections' keep-alives), 26 threads, all named, every other thread parked.

**Core + model in a voice channel** (headless, alone in Lounge, muted): 23.5 MB private, 2.75 % of a core,
**1,388 wakeups/s**, all from the shared core: `decibell-voice-recv` 442/s (a 1 ms read-timeout loop),
`decibell-audio` 197/s (5 ms pacing), PipeWire data loops 2 × 187/s, `decibell-video-recv` 160/s (runs in voice
although nobody streams), cpal in / out 94/s each, runtime 24/s; the model itself 0.9/s. Signed in with 100
users watched and not in voice: 16.2 MB private, 0.23 wakeups/s.

- **Lever not yet taken**: cosmic-text scans all installed fonts and walks them per (family, weight, style)
  query: ~70 ms of the 225 ms to first frame. The text engine work starts with bundled faces only and loads
  system fonts lazily for fallback.
- Private memory counts a single-process app's own binary pages (Private_Clean), which a multi-process app
  shares between its processes: quote private dirty and PSS beside it (Electron, same scenario: 341.7 private,
  253.4 private dirty, 476.7 PSS).

**Shell** (2026-11-26; `target/release/decibell` built `--features dev-local`, 52.9 MB stripped; signed in as `perf1`
with the saved sign-in, Daily Gaming connected with its 298-member roster; `tools/perf/scenarios.sh gpui <scenario>
--settle 20 --duration 60`, hooks `tools/perf/clients/gpui.sh`, results `tools/perf/results/gpui-*-20261126-15*`). **The
chat pane is still a placeholder** (the chat agent's slot), so the `#general` rows hold the shell — server bar, channel
list with voice rosters, member list, user panel — beside an empty pane, not 10k messages. The machine was busy (other
agents compiling): load average 14.5 / 8.3 / 3.3 / 9.3 at the start of startup / idle-home / idle-channel / hidden.

| | Electron 0.9.4 (quick run, §4 above) | This client (shell) |
|---|---|---|
| Startup to a visible window (warm, saved sign-in; median of 5, min–max) | 671 ms (settled 1,178) | **199 ms** (176–209; settled 200) |
| Idle private memory, `#general` open, visible, unfocused (private dirty / PSS / RSS) | 341.7 MB (253.4 / 476.7 / 947.1) | **124.6 MB** (36.0 / 129.6 / 141.1) |
| Same, minimized | 335.6 MB | 102.2 MB (36.2 / 117.8 / 140.7) |
| Home, focused | 315.3 MB | 98.6 MB (21.1 / 107.0 / 121.2) |
| Idle CPU, `#general` visible unfocused / minimized / Home | 14.5 % / 0.54 % / 0.49 % of a core | **0.01 %** / 0.01 % / 0.01 % |
| Idle wakeups, own threads (p50) | 4,292 / s visible; 4 / s minimized | **1 / s** in all three (`system-idle` 1.0 — the core's idle source —, `decibell-rt` 0.2; main thread 0.0); driver threads 0 / s |
| Frames at idle | 276 / s visible; 0 minimized | **0** in all three |
| GPU memory; threads | 43.3 MB; 9 processes / 152 threads | 58.2 MB; 1 process / 38 threads |
| The active tile's glow, window focused | the whole client composites at 276 Hz: 14.5 % of a core, ~4,300 wakeups / s | re-presents only (0 frames drawn): **28 presents / s** (cap 30); ~2.5 % of a core and ~125 own + ~170 driver wakeups / s while focused (p95 of a 30 s run focused 43 % of the time; the focus kept moving on the busy desktop); 0 when unfocused |

- Memory against the target (≤ 114 MB): the visible `#general` row is 124.6 MB total; the NVIDIA Vulkan driver's
  share measured for the skeleton is ~37 MB (§4 above), so the client's own is ~88 MB. Private dirty is 36 MB with the
  roster and the shell's layouts; the ~22 MB between visible and minimized is clean (file-backed binary and driver
  pages touched by drawing) and reclaimable — a 30 s run focused on the same state read 77.5–124.7 MB as the kernel
  dropped them. Not yet broken down further.
- The glow (owner decision, §6): breathing costs ~2.5 % of a core while focused at 30 presents / s, against
  Electron's 14.5 % always. Halving `decibell_shell::BREATHE_FPS` to 15 halves it; 0 if it should not breathe.
- Startup is the window with the shell booting (the core reads its configuration and signs in with the saved sign-in
  meanwhile: `decibell: signed-in` follows ~0.3 s later in the dev markers).

**Windows compile status**: Windows Native Check run 45898166132 (`abffdab`) is green for both jobs, with the platform
work's Windows sides and GPUI patches `0015`–`0019`. The whole client also type-checks for `x86_64-pc-windows-msvc` **on
Linux** now: `gpui-client/tools/win-check.sh` (run it before every push that touches `cfg(windows)` code; it found the
three places where the Windows video backend and attachment playback met, before any CI run). Run 45900404424
(`704dff0`) is the first with the Windows batch's checkpoint 1 and the job's new run steps (shaders through fxc, unit
tests, the no-network self-tests on the runner's WARP device, `tools/perf/windows/row.ps1`): its logs are on
`ci/win-gpui-check-log`. See §1c for what each level of evidence means. Nothing has run on real Windows hardware.

### Desktop integration (`crates/decibell-platform`, 2026-11-26)

Release build with `dev-local`, KDE Plasma 6.8 (KWin 6.8.3) Wayland and XWayland, load average 6–20 (other agents
building). Every self-test runs the app as children with throwaway profiles on a private, empty session bus.

| Self-test | What it showed |
|---|---|
| `single-instance` | the second start on a profile exits 0 after **20 ms** (it hands over in < 1 ms and never starts GPUI); the first, unfocused, is marked by KWin as demanding attention on Wayland (no activation token from a shell; a launcher's token would focus it: §6) and is activated on X11 (`_NET_ACTIVE_WINDOW`); a second profile's instance runs beside the first |
| `deep-link-arg` | `decibell://invite/PLATFORMA1` on the first start is `ServersStore::pending_invite` before sign-in and still after it (as carol); a second start's link replaces it |
| `hotkey-cli` | `--hotkey=toggle_mute` with nothing running exits 0 in 20 ms without opening anything; with an instance, four second starts (`toggle_mute` ×2, `push_to_talk:down` / `:up`) exit in 20 ms each and the instance's voice actions run (`Play(Mute)`, `Play(Unmute)`) without raising the window |
| `attention` | erin (`decibell-headless`) calls dave (the app, unfocused): the window asks for attention and KWin reports `demandsAttention` within ~0.5 s (the KWin query's own time), on Wayland (patch `0017`) and XWayland (the urgency hint); under Do Not Disturb the call rings in and no request is made |
| `taskbar-progress` | `dbus-monitor` on the private bus sees `Update("application://decibell.desktop", …)` with progress 0 → 0.25 → 0.5 → 0.5 (paused: the protocol has no paused state) → hidden, then 0.1 → hidden for an upload; closing with that upload in flight asks and keeps the window, and closes once nothing uploads |
| `keyring-label` | a throwaway gnome-keyring on the private bus holds the at-rest key's item and a test item labelled `Decibell` (patch `0016`); read and delete find them |
| `window-state` | Wayland: resized to 1020 × 720 → quit → reopened at 1020 × 720; maximised → reopened maximised → unmaximised to 1020 × 720. X11: the same with the visible size (1000 × 700, exact after the one-time correction of §5), and a saved place at 100000,100000 reopens on a screen |
| `profile-guard` | with `HOME` a temporary directory and no `DECIBELL_USER_DATA_DIR`, the app and `decibell-headless` use `~/.cache/decibell-dev/gpui-default`; pointed at `~/.config/decibell` both exit 2 and create nothing; the real `~/.config/decibell` never appears |
| `idle-x11` | in a private Xvfb (21.1, `-displayfd`, stopped by its pid; input faked there with XTEST, nowhere else), SYNC `IDLETIME` alarms at a 2 s threshold: idle **2.001–2.002 s** after the last input, active **0.15 ms** after the next (the alarm thread's send, measured from the XTEST request), idle again 2.002 s after it; the `x11-idle` thread woke **0 times** in 3 s Away and 0 in 1 s active at rest; threshold raised to 4 s (no edge at 2 s), lowered to 2 s at 3 s idle (idle edge 0.12 ms later), raised to 5 s while idle (active by the reading, idle at 5.002 s); disable → the thread gone, enable → a new one. Two runs, both passed. MIT-SCREEN-SAVER (SYNC skipped: no X server lets it be switched off): readings only, no thread, no edges; a server without MIT-SCREEN-SAVER either: unsupported. The desktop, read-only: on Wayland the app picks the core's source and starts nothing of this; with `WAYLAND_DISPLAY` empty (XWayland) it picks the X11 source, starts nothing before statuses, then Xwayland 24.1 offers SYNC `IDLETIME` (no MIT-SCREEN-SAVER) and the thread woke 0 times in 5 s; statuses off → the thread gone |
| `content-copy-image` | Wayland and X11 each: three pictures copied with "Copy image" (a 1600 × 900 PNG, 313 KB; a GIF's first frame, 46 KB; 2.8 MB of noise) offered as `image/png` only (no text types), read back by another process (`wl-paste`; `tools/x11_clipboard.py`, INCR for the 2.8 MB) after the window lost the focus, pixels identical; on Wayland a `wl-paste --watch` reader (a clipboard manager's way) got each at once; the owner's clipboard read before and put back after (through Klipper), checked |

**At rest** (the sign-in page, unfocused, 15 s settle + 40 s, `tools/perf/measure.sh`; the same commit before and after
the platform work): threads **35 → 37** (`decibell-instance`, blocked in `accept`; one more `zbus::Connection`
executor, the screen-lock watcher's, blocked on its socket), own wakeups **0 → 0 / s**, frames 0, CPU 0.005 % of a core
both; anonymous memory 26.9 → 27.3 MB, private dirty 41.6 → 42.4 MB (private and PSS moved by tens of MB between
runs of the same binary: the machine was swapping, 17.7 GB of swap in use). The launcher-progress connection exists
only while a progress shows.

**X11 idle source at rest** (2026-11-27, `wip/platform2`, release + `dev-local`; the base `704dff0` built the same way;
sign-in page unfocused, 15 s settle + 40 s of `tools/perf/measure.sh`): Wayland 37 → 37 threads, XWayland
(`WAYLAND_DISPLAY=`) 38 → 38; own wakeups **0.0 → 0.0 / s** on both (driver 4.0, NVIDIA's `[vkps] Update`; 0.5 / s
on one unnamed thread, both builds); 0 frames; CPU 0.005–0.009 % of a core. The X11 source is chosen under XWayland
(`idle source x11`) but on the sign-in page auto-away is off, so it has no connection and no thread. With statuses on
(`--check platform-idle-source`, `DECIBELL_CHECK_HOLD_SECS=75`, Xwayland idle past the 10-minute threshold: the idle
alarm fired at once and the thread waited for input): 39 threads, the one more being `x11-idle`, **0 context switches
in 40 s**, parked in `ppoll`; own wakeups 0.0 / s. (One baseline XWayland run showed the main thread at 2 / s and the
driver at 15 / s with 0 frames, a disturbed run: rerun, 0.0.)

### Stream playback (`crates/decibell-video`, 2026-11-26)

`tools/streamgen/measure.sh <label> 30 <streams>`: `decibell --screen video-test` (release, 1280×800 window on
the 280 Hz display; focus makes no difference: the main window has no inactive frame cap) fed from
`vendor/streams` at the streams' timing, 5 s settle, 30 s sampled by `tools/perf/measure.sh`. Streams are
NVENC with the streamer's settings: 1080p60 at 10 Mbit/s, 1440p120 at 20, 2160p60 at 30. "main" is the four
threads named `decibell` (the main thread and GPUI's helpers), "decoder" the `decibell-video-<n>` threads
(Linux shows the name cut to 15 characters); the feeder thread standing in for the core's receive thread
(0.1–0.3 % of a core, one wakeup per frame) is in the CPU total. "replaced" = published but overtaken by the
next picture before a frame was drawn; "dropped" = shed by the hub.

**Which decoder.** Hardware on every GPU vendor, software only as the last resort (the owner's rule): Vulkan
Video on GPUI's own device first; where that is missing or fails, NVDEC on NVIDIA and VA-API on AMD / Intel;
then software. A decoder that does not open or fails in its first pictures is given up for that codec for the
session, with the reason logged and in the stream's stats; `VideoHub::probe_capabilities` decodes a test frame
per codec to know what to advertise; `DECIBELL_VIDEO_DECODER=vulkan|nvdec|vaapi|software` forces one
(`docs/video-design.md` §0.5). On this machine all four run, VA-API through NVIDIA's NVDEC-backed VA driver;
**nothing has run on an AMD or Intel GPU**: `docs/video-owner-checks.md` is the list for those.

**Every decoder** (2026-11-26, with GPUI patch `0007`; 5 s settle, 20 s sampled, "2x" the same file as two
streams; each row taken twice about half an hour apart, the run at the lower load shown, the other run's CPU and
load in the last column; load average 2–26 during the two passes, so read CPU as an upper bound):

| Run | Decoder | CPU, % of a core | main / decoder threads | Private, MB | Wakeups /s: main; decoder; driver | GPU sm / dec %, fb MB | In 20 s: received / decoded / presented / dropped | Decode p50 / p99, ms | Presented every p50 / p99, ms | Load avg | Other pass: CPU % at load |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1080p60-h264 | vulkan | **4.7** | 2.9 / 1.4 | 94 | 180; 260; 173 | 6.0 / 8.9, 161 | 1200 / 1200 / 1200 / 0 | 2.02 / 4.03 | 16.90 / 18.94 | 4.5 | 3.6 at 5.4 |
| 1440p120-h264 | vulkan | **6.6** | 4.0 / 2.2 | 77 | 352; 498; 142 | 3.9 / 19.6, 186 | 2400 / 2400 / 2396 / 0 | 1.89 / 2.37 | 8.45 / 8.96 | 4.9 | 11.1 at 8.3 |
| 2x1440p120-h264 | vulkan | **10.4** | 5.8 / 3.9 | 96 | 574; 1586; 142 | 8.7 / 36.9, 315 | 2401 / 2241 / 2235 / 160 + 2401 / 2401 / 2396 / 0 | 1.82 / 3.26, 2.88 / 3.65 | 8.45 / 12.03, 8.45 / 12.54 | 5.1 | 18.9 at 11.0 |
| 1080p60-hevc | vulkan | **4.0** | 2.3 / 1.4 | 77 | 178; 182; 171 | 0.2 / 4.5, 303 | 1200 / 1200 / 1200 / 0 | 0.72 / 1.70 | 16.90 / 17.92 | 5.0 | 6.0 at 15.5 |
| 1440p120-hevc | vulkan | **9.3** | 5.2 / 3.6 | 84 | 358; 390; 142 | 2.7 / 8.7, 332 | 2400 / 2400 / 2401 / 0 | 1.12 / 2.37 | 8.45 / 9.47 | 6.4 | 11.4 at 16.2 |
| 2x1440p120-hevc | vulkan | **16.3** | 8.4 / 7.1 | 111 | 584; 1320; 142 | 7.8 / 19.9, 606 | 2400 / 2400 / 2395 / 0 + 2400 / 2400 / 2390 / 0 | 1.18 / 2.50, 1.44 / 2.75 | 8.06 / 11.52, 8.06 / 12.03 | 7.9 | 19.9 at 16.0 |
| 1080p60-av1 | vulkan | **5.2** | 3.2 / 1.6 | 67 | 163; 221; 179 | 2.5 / 4.0, 201 | 1200 / 1201 / 1200 / 0 | 1.25 / 3.52 | 16.90 / 19.97 | 9.2 | 5.8 at 18.9 |
| 1440p120-av1 | vulkan | **11.1** | 7.0 / 3.5 | 115 | 304; 416; 141 | 3.4 / 12.7, 234 | 2400 / 2401 / 2384 / 0 | 1.70 / 3.78 | 8.45 / 11.52 | 13.5 | 11.7 at 22.4 |
| 2x1440p120-av1 | vulkan | **19.5** | 12.8 / 5.8 | 124 | 516; 1158; 141 | 5.5 / 25.7, 411 | 2400 / 2400 / 2373 / 0 + 2400 / 2401 / 2375 / 0 | 1.76 / 5.25, 2.24 / 5.50 | 8.45 / 15.62, 7.81 / 14.08 | 16.0 | 17.6 at 25.1 |
| 1080p60-h264 | nvdec | **6.9** | 3.9 / 2.2 | 204 | 157; 205; 189 | 4.2 / 5.0, 370 | 1200 / 1201 / 1200 / 0 | 1.70 / 4.48 | 16.90 / 22.02 | 20.0 | 6.9 at 26.0 |
| 1440p120-h264 | nvdec | **13.1** | 7.9 / 4.4 | 238 | 358; 502; 142 | 3.5 / 19.1, 393 | 2401 / 2401 / 2385 / 0 | 2.37 / 4.99 | 8.45 / 13.06 | 23.5 | 12.1 at 23.8 |
| 2x1440p120-h264 | nvdec | **21.7** | 11.9 / 7.5 (+ cuda-EvtHandlr 1.5) | 293 | 706; 1553; 142 | 7.8 / 52.0, 487 | 2400 / 2400 / 2401 / 0 + 2400 / 2401 / 2401 / 0 | 2.62 / 3.78, 2.88 / 4.22 | 8.45 / 10.50, 7.55 / 11.01 | 22.2 | 23.3 at 27.1 |
| 1080p60-hevc | nvdec | **7.2** | 3.6 / 2.3 | 234 | 169; 281; 181 | 0.3 / 3.0, 392 | 1200 / 1200 / 1200 / 0 | 2.11 / 6.27 | 16.90 / 20.99 | 21.6 | 7.2 at 25.3 |
| 1440p120-hevc | nvdec | **13.1** | 6.6 / 4.8 (+ cuda-EvtHandlr 1.1) | 254 | 348; 540; 141 | 12.2 / 11.9, 425 | 2400 / 2401 / 2400 / 0 | 2.11 / 5.25 | 8.45 / 11.52 | 22.1 | 13.1 at 24.3 |
| 2x1440p120-hevc | nvdec | **13.7** | 5.8 / 6.1 (+ cuda-EvtHandlr 1.2) | 298 | 596; 965; 142 | 7.0 / 17.6, 550 | 2400 / 2400 / 2399 / 0 + 2400 / 2401 / 2397 / 0 | 1.18 / 2.11, 1.12 / 2.02 | 8.06 / 11.52, 8.06 / 12.03 | 22.0 | 21.4 at 22.1 |
| 1080p60-av1 | nvdec | **4.3** | 2.0 / 1.2 | 215 | 179; 246; 171 | 1.2 / 3.8, 420 | 1200 / 1201 / 1201 / 0 | 1.06 / 1.44 | 16.90 / 16.90 | 17.0 | 6.5 at 22.9 |
| 1440p120-av1 | nvdec | **5.9** | 2.9 / 1.7 | 228 | 356; 543; 142 | 0.8 / 12.2, 472 | 2400 / 2401 / 2401 / 0 | 1.31 / 1.70 | 8.45 / 8.45 | 12.5 | 11.3 at 19.2 |
| 2x1440p120-av1 | nvdec | **17.0** | 8.5 / 6.2 (+ cuda-EvtHandlr 1.5) | 267 | 590; 1053; 142 | 3.2 / 25.8, 644 | 2400 / 2400 / 2398 / 0 + 2400 / 2400 / 2397 / 0 | 1.44 / 2.24, 1.38 / 2.11 | 8.45 / 11.52, 8.06 / 12.03 | 8.1 | 20.5 at 16.9 |
| 1080p60-h264 | vaapi | **6.7** | 3.0 / 2.4 | 238 | 174; 324; 173 | 2.2 / 5.0, 466 | 1200 / 1200 / 1201 / 0 | 1.44 / 3.26 | 16.90 / 18.94 | 9.1 | 7.3 at 20.8 |
| 1440p120-h264 | vaapi | **11.7** | 5.5 / 4.6 (+ cuda-EvtHandlr 1.2) | 278 | 350; 896; 140 | 2.8 / 22.9, 553 | 2400 / 2400 / 2400 / 0 | 2.75 / 5.50 | 8.45 / 11.52 | 11.1 | 13.5 at 19.5 |
| 2x1440p120-h264 | vaapi | **15.4** | 6.5 / 6.9 (+ cuda-EvtHandlr 1.3) | 310 | 585; 1873; 142 | 9.2 / 51.2, 805 | 2401 / 2401 / 2393 / 0 + 2400 / 2400 / 2394 / 0 | 2.62 / 4.48, 2.62 / 4.48 | 7.55 / 12.54, 7.55 / 12.54 | 13.1 | 20.0 at 17.6 |
| 1080p60-hevc | vaapi | **6.2** | 2.5 / 2.3 | 244 | 176; 335; 173 | 0.0 / 2.2, 482 | 1200 / 1200 / 1201 / 0 | 0.98 / 3.65 | 16.90 / 18.94 | 13.1 | 5.7 at 16.9 |
| 1440p120-hevc | vaapi | **11.0** | 4.5 / 4.7 (+ cuda-EvtHandlr 1.4) | 224 | 360; 792; 142 | 5.3 / 12.4, 578 | 2400 / 2400 / 2398 / 0 | 1.95 / 3.01 | 8.45 / 9.47 | 13.0 | 7.2 at 13.2 |
| 2x1440p120-hevc | vaapi | **12.8** | 4.6 / 6.6 (+ cuda-EvtHandlr 1.1) | 319 | 594; 1379; 142 | 6.3 / 17.3, 855 | 2400 / 2400 / 2397 / 0 + 2400 / 2400 / 2398 / 0 | 1.12 / 1.89, 1.12 / 1.70 | 7.55 / 11.52, 7.30 / 11.52 | 9.1 | 11.0 at 11.3 |
| 1080p60-av1 | vaapi | **3.9** | 1.5 / 1.3 | 228 | 179; 331; 171 | 1.5 / 4.0, 474 | 1200 / 1200 / 1201 / 0 | 1.06 / 1.50 | 16.90 / 16.90 | 6.9 | 4.0 at 7.8 |
| 1440p120-av1 | vaapi | **5.4** | 2.5 / 1.9 | 253 | 358; 771; 142 | 0.7 / 12.6, 570 | 2400 / 2400 / 2401 / 0 | 1.31 / 2.24 | 8.45 / 8.96 | 5.1 | 6.5 at 5.7 |
| 2x1440p120-av1 | vaapi | **13.7** | 6.0 / 5.9 (+ cuda-EvtHandlr 1.2) | 293 | 603; 1926; 142 | 17.1 / 32.5, 840 | 2400 / 2400 / 2401 / 0 + 2400 / 2400 / 2399 / 0 | 2.11 / 3.14, 3.01 / 4.22 | 7.81 / 11.52, 7.55 / 12.03 | 4.1 | 9.7 at 4.5 |
| 1080p60-h264 | software | **21.8** | 1.7 / 19.8 | 81 | 182; 158; 172 | 9.9 / 0.0, 74 | 1200 / 1200 / 1200 / 0 | 4.03 / 6.27 | 16.90 / 18.94 | 4.0 | 24.6 at 4.6 |
| 1440p120-h264 | software | **50.3** | 3.1 / 46.9 | 98 | 362; 288; 142 | 6.0 / 0.0, 86 | 2400 / 2400 / 2400 / 0 | 4.48 / 6.02 | 8.45 / 9.98 | 2.8 | 65.3 at 4.8 |
| 2x1440p120-h264 | software | **104.8** | 4.5 / 99.8 | 137 | 580; 716; 142 | 15.7 / 0.0, 114 | 2400 / 2400 / 2400 / 0 + 2400 / 2400 / 2401 / 0 | 4.74 / 6.27, 4.74 / 6.02 | 8.45 / 11.52, 8.06 / 11.52 | 2.4 | 138.8 at 7.8 |
| 1080p60-hevc | software | **31.8** | 1.7 / 29.8 | 91 | 182; 167; 171 | 7.7 / 0.0, 74 | 1200 / 1200 / 1200 / 0 | 5.76 / 7.81 | 16.90 / 18.94 | 2.5 | 33.0 at 8.2 |
| 1440p120-hevc | software | **84.1** | 2.9 / 80.9 | 116 | 362; 252; 142 | 10.2 / 0.0, 86 | 2400 / 2400 / 2401 / 0 | 7.30 / 9.47 | 8.45 / 10.50 | 2.4 | 83.5 at 6.7 |
| 2x1440p120-hevc | software | **78.1** | 2.8 / 74.6 | 214 | 230; 192; 70 | 4.0 / 0.0, 108 | 2400 / 883 / 883 / 1466 + 2400 / 885 / 885 / 1463 | 8.06 / 16.90, 8.06 / 16.90 | 9.47 / 18.94, 10.50 / 17.92 | 2.1 | 168.9 at 5.1 |
| 1080p60-av1 | software | **34.9** | 1.4 / 1.6 (+ dav1d-worker 31.6) | 88 | 182; 188; 171 | 3.3 / 0.0, 74 | 1200 / 1200 / 1200 / 0 | 4.99 / 6.78 | 16.90 / 17.92 | 4.2 | 57.9 at 5.1 |
| 1440p120-av1 | software | **73.1** | 2.8 / 5.3 (+ dav1d-worker 64.6) | 107 | 227; 181; 104 | 2.8 / 0.0, 85 | 2401 / 1475 / 1474 / 927 | 7.55 / 12.54 | 8.45 / 12.54 | 3.0 | 87.0 at 11.4 |
| 2x1440p120-av1 | software | **77.9** | 3.1 / 6.6 (+ dav1d-worker 67.5) | 188 | 175; 149; 63 | 2.5 / 0.0, 102 | 2400 / 606 / 606 / 1794 + 2401 / 602 / 602 / 1799 | 11.52 / 17.92, 11.52 / 16.90 | 11.01 / 17.92, 11.01 / 17.92 | 4.4 | 125.6 at 9.9 |

- Every hardware decoder plays every row, packet to published picture in 1–3 ms, nothing dropped in 53 of the
  54 hardware runs; in one (2 × 1440p120 H.264 on Vulkan Video, the row shown) a stream shed 160 frames once
  and waited for the file's next keyframe: a decoder thread that is not scheduled for three frame intervals
  overflows the three-frame queue, and with the machine at load 20–50 the paced self-tests shed the same way
  on every decoder (`docs/video-design.md` §12.17). Their
  CPU is within each other's noise: at load 4–8, one 1440p120 stream is 5.4–6.8 % of a core and two are
  9.6–10.4 %.
- The vendor decoders cost memory, not CPU: 67–140 MB private with Vulkan Video, 204–307 MB with NVDEC (a CUDA
  context: about 150 MB of host and 200 MB of GPU memory more), 194–319 MB with the VA driver here (its own
  CUDA context). They exist only on a machine where Vulkan Video failed, and only while such a stream plays.
- Software keeps up with 1080p60 of any codec, with one 1440p120 stream of H.264 (50 % of a core) or HEVC
  (84 %) and with two of H.264 (105 %); two 1440p120 HEVC streams and AV1 at 1440p120 drop frames on four
  threads per stream.
- Decoder start: Vulkan Video under 1 ms, NVDEC 65–270 ms, the VA driver 220–670 ms; frames that arrive
  meanwhile are queued (up to 64) and worked off in a burst.

**The present-only path** (GPUI patch `0007`: a present for a new picture encodes the frame the renderer kept
instead of writing the scene to the GPU again; `patches/README.md` §0007), before and after on the same binary:

| | Scene written per present (`DECIBELL_VIDEO_FASTPATH=0`: the renderer before `0007`) | Kept frame (`0007`) |
|---|---|---|
| UI-thread allocations per present (1 × 1440p120, 366 presents counted, two runs each) | 281, 288 | 140, 145 |
| `WgpuRenderer::draw` per present, mean of a 9 s run, three runs each, alternating, at load 5 | 263, 237, 281 µs | 183, 188, 175 µs |
| the same on the quietest machine of the day (load 3.5, one run each, a development build) | 139 µs | 108 µs |
| UI threads' CPU, 2 × 1440p120 (HEVC + AV1), % of a core, two runs each at load 4.0–4.8 | 6.25, 6.11 | 5.04, 4.83 |
| whole process, the same runs | 11.0, 10.8 | 9.8, 9.6 |
| UI threads' CPU, 1 × 1440p120 HEVC, two runs each (load 4.0–8.5) | 3.32, 4.37 | 3.44, 3.62 |
| whole process, the same runs | 5.8, 7.7 | 6.4, 6.8 |

**Earlier series** (Vulkan Video only, before patch `0007`; 30 s sampled). **The machine was never quiet**
(other agents building): two series, the load average at the start of each run in the last column. CPU moves by a factor of two between runs of the same scenario (4.7–7.3 % for one
1440p120 HEVC stream), and not simply with the load: a quieter machine clocks its cores down, and the figure is
time on a core, not work. Read the lowest figure of a scenario as "at most this on a quiet machine", and the
counts, wakeups and GPU columns as stable.

Series 2 (load average 1.3–8.3):

| Run | CPU, % of a core | main / decoder threads | Private / PSS, MB | Wakeups /s: main; decoder; driver | GPU sm / dec %, fb MB | In 30 s: received / decoded / presented / replaced / dropped | Decode p50 / p99, ms | Presented every p50 / p99, ms (source) | Load avg |
|---|---|---|---|---|---|---|---|---|---|
| 1080p60-h264 | **4.1** | 2.6 / 1.1 | 97.6 / 113.9 | 180; 238; 173 | 0.0 / 5.8, 161 | 1800 / 1800 / 1800 / 1 / 0 | 1.82 / 4.22 | 16.90 / 18.94 (16.67) | 1.56 |
| 1080p60-hevc | **4.7** | 2.9 / 1.4 | 79.1 / 105.9 | 180; 178; 172 | 4.4 / 2.5, 304 | 1800 / 1800 / 1798 / 3 / 0 | 0.88 / 3.26 | 16.90 / 18.94 (16.67) | 4.18 |
| 1080p60-av1 | **3.4** | 2.1 / 1.0 | 119.8 / 122.5 | 180; 237; 171 | 9.6 / 4.1, 202 | 1800 / 1801 / 1801 / 0 / 0 | 1.82 / 4.48 | 16.90 / 18.94 (16.67) | 5.19 |
| 1440p120-h264 | **6.8** | 4.5 / 2.0 | 129.1 / 131.0 | 360; 586; 142 | 9.5 / 28.7, 187 | 3600 / 3600 / 3601 / 0 / 0 | 3.14 / 4.74 | 8.45 / 9.98 (8.33) | 4.29 |
| 1440p120-hevc | **7.3** | 4.2 / 2.6 | 138.1 / 140.0 | 359; 476; 141 | 12.8 / 11.7, 332 | 3601 / 3601 / 3601 / 1 / 0 | 1.57 / 3.65 | 8.45 / 10.50 (8.33) | 5.00 |
| 1440p120-av1 | **10.2** | 6.7 / 3.0 | 120.5 / 122.4 | 358; 505; 142 | 15.1 / 14.0, 235 | 3600 / 3601 / 3601 / 0 / 0 | 2.37 / 5.25 | 8.45 / 11.01 (8.33) | 4.93 |
| 2x1440p120 | **13.6** | 8.4 / 4.6 | 147.2 / 149.1 | 720; 1029; 142 | 25.4 / 28.0, 509 | 3601 / 3601 / 3600 / 0 / 0 + 3600 / 3601 / 3601 / 0 / 0 | 1.31 / 2.62, 1.89 / 3.14 | 8.45 / 9.98 (8.33), 8.45 / 10.50 (8.33) | 8.31 |
| 2160p60-h264 | **3.3** | 1.9 / 1.1 | 141.7 / 143.8 | 180; 409; 169 | 7.3 / 30.4, 259 | 1800 / 1800 / 1800 / 0 / 0 | 6.78 / 8.45 | 16.90 / 17.92 (16.67) | 7.59 |
| 2160p60-hevc | **3.7** | 1.8 / 1.6 | 159.7 / 161.8 | 180; 265; 172 | 5.4 / 11.7, 412 | 1800 / 1800 / 1801 / 0 / 0 | 3.01 / 5.25 | 16.90 / 17.92 (16.67) | 5.36 |
| 2160p60-av1 | **3.2** | 1.9 / 0.9 | 121.1 / 123.0 | 180; 312; 170 | 1.2 / 12.1, 327 | 1800 / 1800 / 1800 / 0 / 0 | 4.74 / 7.30 | 16.90 / 18.94 (16.67) | 3.73 |
| 1440p120-hevc-mirror | **5.7** | 3.3 / 2.0 | 138.1 / 140.0 | 360; 479; 142 | 14.4 / 10.3, 332 | 3600 / 3600 / 3601 / 0 / 0 | 1.50 / 3.65 | 8.45 / 10.50 (8.33) | 3.00 |
| sw-1080p60-h264 | **21.1** | 1.7 / 19.1 | 127.1 / 128.9 | 180; 138; 170 | 5.8 / 0.0, 73 | 1800 / 1801 / 1800 / 0 / 0 | 4.22 / 6.78 | 16.90 / 18.94 (16.67) | 2.72 |
| sw-1080p60-av1 | **35.0** | 1.7 / 1.6 (+ dav1d 31.4) | 131.9 / 134.6 | 180; 197; 171 | 7.0 / 0.0, 73 | 1800 / 1800 / 1800 / 0 / 0 | 5.50 / 8.96 | 16.90 / 19.97 (16.67) | 2.27 |
| x11-1440p120-hevc | **4.7** | 2.8 / 1.6 | 148.8 / 152.9 | 359; 448; 142 | 11.4 / 11.2, 333 | 3600 / 3600 / 3601 / 0 / 0 | 1.44 / 3.39 | 8.45 / 9.98 (8.33) | 1.67 |
| x11-2x1440p120 | **7.8** | 4.1 / 3.2 | 158.5 / 160.5 | 493; 1517; 142 | 17.3 / 28.0, 510 | 3600 / 3600 / 3600 / 1 / 0 + 3600 / 3601 / 3600 / 1 / 0 | 1.31 / 2.62, 2.50 / 3.78 | 7.04 / 11.52 (8.33), 7.30 / 11.52 (8.33) | 1.27 |

Series 1 (load average 3.4–8.7), the same code:

| Run | CPU, % of a core | main / decoder threads | Private / PSS, MB | Wakeups /s: main; decoder; driver | GPU sm / dec %, fb MB | In 30 s: received / decoded / presented / replaced / dropped | Decode p50 / p99, ms | Presented every p50 / p99, ms (source) | Load avg |
|---|---|---|---|---|---|---|---|---|---|
| 1080p60-h264 | **3.0** | 2.0 / 0.8 | 126.4 / 127.4 | 180; 235; 173 | 4.5 / 6.1, 161 | 1800 / 1800 / 1801 / 0 / 0 | 1.63 / 3.78 | 16.90 / 18.94 (16.67) | 6.98 |
| 1080p60-hevc | **3.2** | 1.9 / 1.0 | 131.0 / 132.0 | 180; 224; 171 | 0.0 / 1.9, 304 | 1800 / 1800 / 1801 / 0 / 0 | 0.91 / 3.65 | 16.90 / 18.94 (16.67) | 5.73 |
| 1080p60-av1 | **2.8** | 1.8 / 0.8 | 120.0 / 121.6 | 180; 234; 170 | 0.0 / 3.8, 202 | 1800 / 1801 / 1801 / 0 / 0 | 1.76 / 4.22 | 16.90 / 18.94 (16.67) | 6.19 |
| 1440p120-h264 | **5.2** | 3.3 / 1.5 | 124.6 / 128.7 | 356; 630; 142 | 6.8 / 25.3, 187 | 3600 / 3600 / 3551 / 50 / 0 | 2.50 / 4.22 | 8.45 / 10.50 (8.33) | 3.95 |
| 1440p120-hevc | **5.3** | 3.0 / 1.9 | 138.7 / 139.8 | 360; 478; 142 | 9.8 / 9.7, 332 | 3600 / 3600 / 3597 / 4 / 0 | 1.50 / 3.52 | 8.45 / 10.50 (8.33) | 4.94 |
| 1440p120-av1 | **5.6** | 3.6 / 1.6 | 119.9 / 121.6 | 360; 519; 142 | 8.6 / 14.2, 235 | 3600 / 3601 / 3601 / 0 / 0 | 2.24 / 4.99 | 8.45 / 11.01 (8.33) | 3.68 |
| 2x1440p120 | **17.3** | 10.9 / 5.7 | 148.9 / 150.1 | 712; 1472; 142 | 25.8 / 28.0, 509 | 3601 / 3601 / 3601 / 1 / 0 + 3601 / 3602 / 3602 / 0 / 0 | 1.38 / 2.88, 2.50 / 4.22 | 8.45 / 9.98 (8.33), 7.30 / 11.01 (8.33) | 3.42 |
| 2160p60-h264 | **5.2** | 3.1 / 1.6 | 142.2 / 143.4 | 180; 423; 170 | 5.6 / 32.0, 259 | 1800 / 1800 / 1800 / 0 / 0 | 7.04 / 8.45 | 16.90 / 17.92 (16.67) | 5.49 |
| 2160p60-hevc | **5.5** | 2.7 / 2.3 | 160.3 / 161.4 | 180; 276; 172 | 14.0 / 11.0, 412 | 1800 / 1800 / 1800 / 0 / 0 | 3.39 / 5.50 | 16.90 / 17.92 (16.67) | 7.81 |
| 2160p60-av1 | **3.9** | 2.3 / 1.2 | 104.5 / 113.6 | 180; 310; 171 | 7.7 / 16.9, 327 | 1802 / 1803 / 1803 / 0 / 0 | 4.03 / 6.27 | 16.90 / 17.92 (16.65) | 6.82 |
| 1440p120-hevc-mirror | **6.8** | 4.0 / 2.4 | 138.6 / 139.7 | 360; 473; 142 | 13.0 / 11.3, 332 | 3600 / 3600 / 3601 / 0 / 0 | 1.50 / 3.65 | 8.45 / 10.50 (8.33) | 5.52 |
| sw-1080p60-h264 | **23.6** | 2.2 / 21.1 | 102.4 / 115.9 | 180; 138; 171 | 5.8 / 0.0, 73 | 1800 / 1801 / 1801 / 0 / 0 | 4.22 / 8.06 | 16.90 / 19.97 (16.67) | 5.01 |
| sw-1080p60-av1 | **37.5** | 2.0 / 1.8 (+ dav1d 33.3) | 121.2 / 128.5 | 180; 200; 172 | 8.0 / 0.0, 73 | 1800 / 1800 / 1800 / 0 / 0 | 5.76 / 9.47 | 16.90 / 18.94 (16.67) | 5.35 |
| x11-1440p120-hevc | **12.0** | 7.4 / 4.2 | 138.2 / 144.6 | 359; 428; 142 | 12.3 / 11.0, 333 | 3600 / 3600 / 3601 / 0 / 0 | 1.63 / 3.78 | 8.45 / 10.50 (8.33) | 4.10 |
| x11-2x1440p120 | **17.8** | 10.2 / 6.9 | 158.6 / 159.6 | 475; 1217; 142 | 20.6 / 28.0, 510 | 3600 / 3600 / 3599 / 1 / 0 + 3600 / 3601 / 3596 / 5 / 0 | 1.57 / 3.14, 2.11 / 3.39 | 8.45 / 12.03 (8.33), 8.06 / 12.03 (8.33) | 8.67 |

- **No stream** (the same screen, nothing to play): 0.01 % CPU, 0 wakeups / s of our threads, 107 MB private
  (25.7 MB dirty), 58 MB of GPU memory. A stream adds 10–50 MB of private memory depending on codec and size
  (mostly the driver's decode session) and 100–450 MB of GPU memory (the decoder's reference pool; the five
  slots are 16 / 28 / 62 MB at 1080p / 1440p / 2160p). After the stream ends everything of it is freed
  (`video-idle`: 0 threads, 0 textures, 0 frames drawn or presented over 5 s).
- **Frames**: in every hardware run every frame received was decoded and none was dropped; 0–4 of 3,600
  pictures were overtaken before a frame was drawn, except one run under load (1440p120 H.264, series 1: 50).
  Pacing: pictures reach a frame every 8.45 ms at p50 for an 8.33 ms source and every 16.9 ms for 16.67 ms (the
  histogram's buckets are 4–6 % wide), p99 within 2.7 ms of the source interval.
- **Wakeups per frame**: 3 on the main thread (the presenter's wake, the frame, the compositor's callback),
  4–5 on the decoder thread (H.264 at 2160p: 7), 0 anywhere when no picture arrives. The driver's
  `[vkps] Update` thread wakes 142 times a second in any process with a swapchain.
- **Small views**: the `--mirror` row adds a 384×216 mini-player of the 1440p stream (the 4×4-tap
  minification filter of patch `0005`): within the noise of the row without it (5.7–6.8 against 4.7–7.3 % CPU,
  13.0–14.4 against 9.8–12.8 % GPU `sm`); with the filter compiled out the mirror row measured 7.2 % CPU and
  18 % `sm`, i.e. the filter has no measurable cost.
- **Allocations** (`tools/streamgen/malloc-count.c`, 1440p120 HEVC): our Rust code allocates nothing per
  frame (`cargo test -p decibell-video --test alloc`: 0 over 100 steady-state frames, all three codecs, and
  again after a decoder was replaced); the decoder thread sees 38 `malloc` calls per frame with Vulkan Video,
  20 with NVDEC, 35 with VA-API and 17 in software, all inside FFmpeg and the drivers; the main thread 140–145
  per presented frame (281–288 before patch `0007`), what wgpu and the driver need for any frame
  (`docs/video-design.md` §12.6).
- **Against the prototype** (`docs/video-design.md` §11: 2.8–3.9 % for 1080p60, 4.1–4.4 % for 1440p120,
  7.5 % for 2 × 1440p120, the quietest runs of its day). The prototype binary measured again today with the
  same tool, between the two series: **8.5 %** for 1 × 1440p120 HEVC (main 5.2, decoder 2.9; 160 MB private)
  and **20.1 %** for 2 × 1440p120 (main 13.1, decoders 6.3), against this crate's 4.7–7.3 % and 7.8–17.3 %
  (139 MB private). So: not worse than the prototype like for like; the absolute numbers of both need a quiet
  machine.
- **Against Electron**: not measurable yet. A like-for-like row needs the streamer bot (two accounts streaming
  these same `.dbv` files into a voice channel of the local stack), Electron watching both in its grid with the
  window visible, and this client doing the same through the model (so the core's receive, FEC and decrypt
  cost is in both). The Qt spike's Windows figures for the same streams (Electron 31.5–33.1 % for one
  1440p120 stream, 52.6 % for two) put the target for two at ≤ 17.5 %.
- **Modes**: all ten video self-tests (`video-hw`, `-idle`, `-two`, `-sw`, `-recover`, `-switch`, `-nvdec`,
  `-vaapi`, `-order`, `-fastpath`) also pass with `DECIBELL_VIDEO_SHARED_QUEUE=1` (the single-queue mode AMD /
  Intel would use, forced on NVIDIA) and under XWayland; `video-sw` and `video-idle` with
  `DECIBELL_VIDEO_UPLOAD=wgpu`; `video-fastpath` under `crates/decibell-video/tools/alloc-count.c` (137
  allocations per present on the UI thread, budget 170).

### Stream playback in the app (`wip/integrate-b`, 2026-11-26)

The whole path: `tools/perf/streambot.sh` streamers (headless `perf4`, and `perf5` for the second stream:
`tools/dev/local-stack.sh top-up`) send `.dbv` recordings through the community's relay, MLS-sealed; the client
(perf3, release + `dev-local`, in Lounge muted and deafened) receives, reassembles, opens and decodes them with
the decoder the probe found (Vulkan Video for all three codecs here) and presents them large, visible, the desktop
focused. `tools/perf/scenarios.sh gpui watch-1 | watch-2 --quick [--streamers perf4,perf5] --dbv …` (15 s
settle, 30 samples at 1 s). Wakeups per second by thread group: **video** = the `decibell-video-*` threads (the
hub's decoder thread per stream and the core's video receive thread), **UI** = the main thread and GPUI's
helpers, **voice** = the audio threads of the voice session the watcher is in (device clocks and the 5 ms tick,
kept by the owner's rule), driver threads 142–180 / s on top. The machine was never quiet (other agents'
builds: 1–8 `rustc` at 100 %, `kswapd` busy): the load average at the start of each row is its last column.

| Scenario | Stream(s) | CPU % of a core, mean / p95 | Wakeups / s: video; UI; voice | GPU decode % | Private MB mean (swapped out) | Received / decoded / presented per s, per stream | Dropped | Load |
|---|---|---|---|---|---|---|---|---|
| watch-1 | 1080p60 H.264 | 5.6 / 6.2 | 715; 177; 760 | 4.6 | 181.9 (0) | 60.0 / 60.0 / 59.9 | 0 | 7.5 |
| watch-1 | 1080p60 HEVC | 5.2 / 6.5 | 604; 180; 760 | 1.2 | 130.9 (0) | 60.0 / 60.0 / 60.0 | 0 | 6.3 |
| watch-1 | 1080p60 AV1 | 7.3 / 7.6 | 690; 181; 760 | 3.4 | 84.1 (10.5) | 60.0 / 60.0 / 60.0 | 0 | 3.2 |
| watch-1 | 1440p120 H.264 | 7.2 / 8.2 | 1,296; 356; 760 | 19.7 | 111.7 (0) | 120.0 / 120.0 / 118.2 | 0 | 8.0 |
| watch-1 | 1440p120 HEVC | 8.9 / 9.5 | 1,446; 356; 760 | 9.6 | 146.0 (0) | 120.0 / 120.0 / 120.0 | 0 | 9.6 |
| watch-1 | 1440p120 AV1 | 8.2 / 8.5 | 1,465; 356; 760 | 13.2 | 111.6 (0) | 120.0 / 120.0 / 120.0 | 0 | 5.2 |
| watch-2 | 2 × 1080p60 H.264 | 10.8 / 12.7 | 1,397; 358; 760 | 10.9 | 141.3 (0) | 60.0 / 60.0 / 60.0, twice | 0 | 6.1 |
| watch-2 | 2 × 1080p60 HEVC | 7.2 / 7.5 | 1,239; 359; 760 | 8.0 | 148.5 (0) | 60.0 / 60.0 / 60.0, twice | 0 | 3.6 |
| watch-2 | 2 × 1080p60 AV1 | 11.2 / 12.3 | 1,803; 355; 760 | 8.3 | 126.6 (9.9) | 60.0 / 60.0 / 60.0 and 59.7 | 0 | 6.6 |
| watch-2 | 2 × 1440p120 H.264 | 14.8 / 15.6 | 3,401; 710; 760 | 41.6 | 87.3 (38.0) | 120.0 / 120.0 / 119.8 and 119.9 | 0 | 13.1 |
| watch-2 | 2 × 1440p120 HEVC | 14.1 / 15.8 | 3,019; 713; 760 | 17.8 | 166.3 (0) | 120.0 / 120.0 / 119.9 and 119.8 | 0 | 6.5 |
| watch-2 | 2 × 1440p120 AV1 | 12.6 / 18.4 | 3,044; 716; 760 | 23.9 | 135.4 (0) | 120.0 / 120.0 / 119.6 and 119.5 | 0 | 4.5 |

- **Every frame of every row was decoded and none shed**, two 1440p120 streams of each codec included, with
  the machine at load 3–13; presented is within 0.5 frames a second of received (a picture overtaken before
  the compositor's frame is not drawn).
- **CPU**: one 1080p60 stream 5–7 % of a core, one 1440p120 7–9 %, two 1440p120 13–15 %, of which the voice
  session's audio threads are 1.8–2.6 % in every row. Rows at load 8–13 read high; none was repeated on a quiet
  machine because there was none.
- **Wakeups** per frame: about 3 on the UI threads (356 / s for one 120 fps stream, 713 for two) and 10–12 on
  the video threads (the decoder's wait for each picture's copy, the receive thread's per packet), as in the
  crate's own measurements above.
- **Memory** moved between 84 and 182 MB private from row to row with the same build, and three rows had
  part of the process swapped out: the machine was short of memory (`kswapd` at 44 % of a core in two rows).
  These are not numbers to judge the RAM target by: that target is the idle one, and the driver's share
  (about 60 MB of any Vulkan process on NVIDIA, CLAUDE.md's rule) is in every figure. Take them again on a
  quiet machine with `scenarios.sh gpui watch-1` (without `--quick`).
- **Against Electron**: its watch baseline was not taken (the target row "Watching 2 streams" above is
  still pending on `scenarios.sh electron watch-2 --streamers perf4,perf5`, which the new account makes possible).

**The decoder queue under starvation** (`decibell --selftest video-starve`, 1440p120 HEVC on Vulkan Video, load
9–19): the decoder thread held for 60 ms, three times: the queue reaches 7 frames, 0 shed, 0 keyframe requests,
4 pictures overtaken, the queue empty again 14.6–15.3 ms and 2 frames after the gap. Held for 400 ms: overflow
at 13 frames (100 ms), 60 shed, two keyframe requests, playing on on the same decoder. With the queue at three
frames the whole `video-*` suite failed some runs at load averages above 15 ("N frames dropped"); two full
passes of this work at load 10–25 passed every one of them (and a third at load 8–12).

**A stall** (`video-stall`, `voice-stall`): "stalled" 3.01–3.03 s after the last frame; while stalled 0 frames
drawn, 0 presented, 0 decoder threads; a picture again 40 ms (fed directly) to 100 ms (through the relay)
after the streamer resumes.

**The probe at start-up**: 60–132 ms on its own thread after the first frame (Vulkan Video, three codecs);
first frame before / after the wiring: medians of 6 warm starts 311 and 251 ms before, 342 and 218 ms after
(two alternating passes, load 5–18, single runs 183–507 ms): no difference outside the noise.

**Views rendered per change** (`render-cost`, GPUI patch `0014`, load 6 → 4): a speaking ring on a 12-tile
stage 18.2 → 5.0 views and 2,653 → 2,087 µs of main thread; the same ring in the channel list with a text
channel and its member list open 9.5 → 3.0 and 2,624 → 1,662 µs; a key typed under the message list 3.0 → 2.0
and 941 → 873 µs; a message arriving 3.0 → 2.0 views and no time difference outside the noise (1,021 → 977 and, in a second run,
1,002 → 1,073 µs) (`patches/README.md` §0014).

### VA-API on NVIDIA's shim: stale pictures are the driver's (audit 2, L-12; `wip/fix2-last`, 2026-12-04)

`video-vaapi` failed about one run in three here (3 of 10 on the head's code) in two ways: "the picture of frame 33
carries barcode 27" (an older picture read back) and "the window's last frame differs from software decode's
(15 to 17 of 255 per channel)" (the last frame shown is an older one). The pictures read are older by a few
frames (barcode 27 at frame 33, 23 at 27): what the same pool surface held before, not a torn or newer picture. The VA driver here is the NVDEC-backed
shim (`libva-nvidia-driver` 0.0.18, nvidia-utils 620.85.02). Our path, read for a race the shim could expose:
`av_hwframe_map` runs `vaSyncSurface` and `vaExportSurfaceHandle`; the surface's planes are imported once (by
DMA-BUF inode) and copied into a slot in one submission whose fence the decode thread waits for; only then is the
mapped frame unreferenced and the surface handed back to FFmpeg's pool; FFmpeg returns pictures in display order.
Nothing reuses a surface before the copy ended, and the copy can't run before the sync. Measured:
- a 5 ms wait between the map and the copy (experiment build, not kept): 0 of 10 runs failed, every codec's last
  frame identical to software decode's (0.000): the picture reaches the exported DMA-BUF after `vaSyncSurface`
  returned;
- `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (read) on every plane of every picture before the copy, waiting on what it
  gives: the export always worked and no fence was ever pending, and the failures stayed (2 of 10): the shim's
  write carries no fence a consumer could wait on.
So the shim breaks VA-API's contract (`vaSyncSurface` "blocks until all pending operations on the render target
have been completed", va.h), which is what our path relies on; the shim's own code wasn't read.
Nothing in our path changes for it (a fixed sleep would be a guess on every driver). `video-vaapi` says so: on an
NVIDIA GPU these two failures are reported INCONCLUSIVE with this explanation; on AMD and Intel they still fail.

### Attachment playback (`wip/media`, 2026-11-26)

`docs/media-design.md` has the design and every number with how it was taken; in short (release build, RTX 4080,
load average 5–10 from other agents' builds):

| | |
|---|---|
| FFmpeg prefix (static archives) | 79 → 93 MB |
| `decibell` (release, stripped, `dev-local`) | 81,809,000 → 85,716,456 B with the new prefix (+3.9 MB), 86,258,696 B with the engine, the players and their self-tests (+4.4 MB, +5.4 % in all) |
| A/V sync, 60 s (headless: hand-over against the sample heard) | max 0.14 ms, mean 0.02 ms, 0 of 1,500 pictures dropped |
| Seek | the picture covering the target (≤ half a picture: 20 ms at 25 fps); the target's sample exactly (0 samples off) |
| Largest step handed to the device over every transition | 0.00164 of full scale from a half-scale constant (the 10 ms raised cosine's steepest: 0.00167) |
| Rust allocations in the steady state | 0 over 100 pictures + 4 s of sound; 0 over 4 s of sound alone |
| Cards at rest (`media-idle`) | 0 frames, 0 presents, no thread |
| 1080p60 H.264 playing, controls hidden | Vulkan Video; 60.2 pictures / s, 0 dropped; the window draws 0 frames; 3.0 % of a core in all (UI thread 1.2 %, decoder thread 1.0 %, control thread 0.5 %); wakeups / s: UI 148, decoder 127, control 60 |
| Paused | 0 pictures, 0 frames, 0 presents, 0 ms of CPU; the audio device closed after 250 ms of silence; two parked threads and the decoder session kept |
| Click → first picture | 50–62 ms (memory source); 58 ms from the local stack's attachment service (`media-live`; a seek 45 s ahead: 558 ms, a new range request and the decode from the keyframe 5 s before) |
| Private memory, 1080p60 clip: before / playing / after | 186.0 / 244.2 / 198.3 MB (the 43 MB test clip is held in memory while it plays; +12 MB stay afterwards, not attributed yet: `media-design.md` §8) |

The stream path after the changes to `decibell-video` (additive: `video-design.md` §0.11): `cargo test -p
decibell-video` 37 + 2 passed. One run of `boot`, `idle-frames` and every `video-*`, `voice-*`, `chat-*` and
`content-*` self-test on this build (40 tests, 10 minutes, load average 3–13 with other agents' builds and
windows on the same desktop): **37 passed**, among them `video-hw`, `video-nvdec`, `video-vaapi` (each decoder's
picture against software decode), `video-order`, `video-starve`, `video-stall`, `video-fastpath`, `voice-watch`,
`voice-stall`. Three failed in that run and **passed when run alone** right after (load average 3–5), all three
on frame counts or pointer focus, none on decoding: `video-recover` ("the window was still drawing after 10 s"),
`chat-hover` ("no tooltip on the Reply action"), `content-gif` ("the GIF kept drawing off screen": 2 frames in
1 s).

### Audio: sounds, the mic test, device changes (`wip/core-audio`, 2026-11-26)

Measured by the wiring agent with `tools/perf/measure.sh` (20 s settle + 60 s), release builds.

- **Idle app** (perf1, unfocused, `DECIBELL_CUE_SINK=off`, load ~2): own wakeups 0.55 / s (`decibell-rt` 0.3,
  main 0.2), 0.01 % CPU, 86.1 MB private, 37 threads. No `decibell-cue`, `decibell-mic-test` or
  `decibell-audio-devices` thread exists (each lives only while a sound plays without voice, a test runs, a
  device list is on screen).
- **Voice session** (`decibell-headless` as perf5, alone in Lounge, muted, on a PipeWire null sink through the
  pulse PCM, load ~3): 690 wakeups / s (766 in the voice-plane table's row A; 688 on null sinks there).
  `decibell-audio` 197.7, cpal in / out 100.2 / 93.9, `decibell-voice-recv` 0.3, runtime 6.0, the sound
  server's two loops 145 each. Our threads did not rise. The app itself in voice (which has the cue player)
  was not measured.
- **A sound outside voice**: the stream's open took 171 ms the first time and 91–113 ms after (the core's
  ignored test `cue::tests::open_latency_into_a_null_sink`, a named null sink through the pulse PCM, load ~10);
  the OS-default path the app uses was not measured (it would open the real device).
- Self-tests (`settings-audio-meter`, `voice-cues`, `call-ring`): a sink appearing is listed ~452 ms later and
  gone ~453 ms after removal (the 400 ms debounce included); the ring loops every 2.00 s; 244 ms after leaving
  voice nothing is open. **Every voice self-test now plays and captures on a null sink the test's parent
  makes** (`decibell_harness::test_audio`, `DECIBELL_CUE_SINK`); before, they opened the desktop's real
  devices muted. `CONVENTIONS.md`'s voice / settings self-test notes don't say this yet.

### Attachment playback, second pass (`wip/media2`, 2026-11-27)

Release build, RTX 4080 (NVIDIA 595), KDE Wayland; other agents' builds ran beside every number (load average
1.2 to 3.9, noted per row). `docs/media-design.md` has the design.

| | |
|---|---|
| `media-rotation` (the window's frame read back) | 90 / 180 / 270: the box has the turned aspect (360 × 640 px for a stored 128 × 72), the stored picture's marked corners are where the turned picture has them (white 255, black 0, grey 93), Vulkan Video |
| `media-vp9-hw` | Vulkan Video and NVDEC each draw exactly what software draws (mean difference 0.000, largest 0 of 255), 50 of 50 pictures, 0 late; by itself a VP9 file gets Vulkan Video |
| `media-10bit` | HEVC Main 10, AV1 10-bit, VP9 profile 2: Vulkan Video = software, pixel for pixel; grey drawn at 93.0 (SDR value 93.2). PQ: 88.0 (the formula: 88.3). HLG: 91.0 (91.5). NVDEC refuses 10-bit (software then); 16-bit planes: yes |
| `media-output-device` (two null sinks) | switch off: on the voice output sink after 156 ms, its monitor peaks at 0.200, the other at 0.000; switch on: moved in 349 ms; the device behind it changed: moved in 394 ms; nothing of ours on the desktop's default sink at any point; the file went on (2.2 → 6.8 s) |
| A device change, sample by sample (`cargo test -p decibell-media`) | 250 ms without sound on either device (the old stream's settle), the file advanced 590.0 ms in 590.2 ms of wall clock across it (−0.24 ms), the largest step on either device within the ramp's |
| `media-poster` | the card shows the last picture (two plane textures kept, no decoder thread), 0 frames in 3 s with it on screen, "Paused at 0:01", the next play resumes; another channel: no poster, 0 textures |
| `media-sealed`, 1080p60 clip (42.7 MB, 652 chunks) in `#vault` | the server holds 42,691,631 B of ciphertext and none of the clip's bytes; first picture 25 ms after the click; open + first picture 4 % of the file (25 chunks), a seek to 25.5 s: 1 range request, 7 % (43 chunks), picture after 151 ms, +0.0 ms from the target; no plaintext in the profile's 7 files (3 KB), in what the process wrote to the temp directory, or in a file it holds open |
| `media-memory`, the same clip from the attachment service, three play / drop cycles | 80.3 MB before; 102.9 MB playing; after each drop 80.2 / 81.5 / 82.0 MB (was +12.3 MB after one: glibc's arenas of the exited threads, now trimmed at the player's end; 0.15 to 0.44 ms) |
| `tools/perf` `media-play-h264` (1080p60), main window, focused / unfocused | GPUI: Vulkan Video, 60.0 pictures / s of 60, 0 late, 0 dropped, 0 window frames drawn, 4.0 / 4.9 % of a core, 575 / 525 own wakeups / s, GPU decoder 10 %, 181.5 MB private (107.3 after). Electron: 59.97 of 60, 49.4 / 53.1 % of a core, 6696 / 6728 wakeups / s, GPU decoder 0 % (software decode), 460 / 466 MB |
| `media-play-vp9` (1080p30) | GPUI: Vulkan Video, 29.98 of 30, 0 late, 3.1 / 2.8 % of a core, 374 / 328 wakeups / s, 116.8 MB. Electron: 29.99 of 30, 40.1 / 37.5 % of a core, 6927 / 6908 wakeups / s, 406.9 MB |

### Screen share encode and the malloc pin (audit 2 D-13, D-26, D-14; `wip/fix2-streams-core`, 2026-12-04)

No-LTO release build of the branch, RTX 4080 (NVIDIA 620.85), KDE Wayland. **Not a quiet machine**: other agents'
builds ran beside every row, and the owner was playing a game (Wow.exe at 230 % of a core, Discord at 77 %:
load average 8 to 11). Read the CPU columns as rough; the frame counts are what the encoder thread did.

**Encode, `quality_bench`** (NVENC, the presets' bitrates, 6 s of each kind of content, `DECIBELL_BENCH_RATE_ONLY=1`):
the time an encode call holds the encoder thread, p50 / p99 ms, which includes NVENC's copy of the capture buffer
into its input surface (read in place since D-2).

| Size, rate, kbps | H.264 game / text | HEVC game / text | AV1 game / text |
|---|---|---|---|
| 1920×1080 120, 10 000 | 2.79 / 6.60 · 2.69 / 8.74 | 2.81 / 5.20 · 2.72 / 8.27 | 2.39 / 5.40 · 2.69 / 6.88 |
| 2560×1440 120, 20 000 | 3.77 / 7.73 · 4.16 / 12.89 | 3.76 / 8.49 · 3.83 / 10.91 | 3.77 / 8.93 · 2.41 / 4.36 |
| 3840×2160 60, 20 000 | 13.12 / 28.66 · 5.48 / 7.86 | 8.58 / 22.67 · 6.93 / 14.75 | 8.21 / 17.74 · 7.32 / 13.67 |
| 3840×2160 120, 20 000 | 8.11 / 15.92 · 5.40 / 9.41 | 8.70 / 17.73 · 5.24 / 10.01 | 8.38 / 20.41 · 4.62 / 7.08 |

**Through the whole stream path, `voice-golive-nvenc`'s measurement mode** (`DECIBELL_GOLIVE_SOURCE=WxH@fps
DECIBELL_GOLIVE_MEASURE=kbps`: the fake portal's test pattern, the real PipeWire capture, NVENC, the sender with
its pacing; 10 s counted after 3 s; `stream_counters`):

| Source, kbps | Captured / s (skipped at the queue) | Encoded / sent / s | Encode, mean ms | Send, ms a frame | Pacing sleep, ms a frame (frames paced) |
|---|---|---|---|---|---|
| 1280×720 60, 6 000 (the self-test itself) | 60.0 (0) | 60.0 / 60.0 | 2.4 to 3.3 | 0.03 to 0.04 | 0 (0 of 360) |
| 1920×1080 120, 20 000 | 120.0 (0) | 120.0 / 120.0 | 1.54 | 0.05 | 0 (0 of 1200) |
| 2560×1440 120, 20 000 | 120.0 (0) | 120.0 / 120.0 | 2.74 | 0.05 | 0 (0 of 1200) |
| 2560×1440 60, 20 000 | 60.0 (0) | 60.0 / 60.0 | 2.4 to 5.2 | 0.05 | 0 |
| 3840×2160 60, 20 000 | 60.0 (0) | 60.0 / 60.0 | 6.19 | 0.05 | 0 (0 of 600) |
| 3840×2160 120, 20 000 | not measured: the test source delivered 3 frames and stopped (twice) | | 5.2 to 11.4 on the repeats | | |

So after the pacing change (D-13), at the presets' bitrates the encoder thread does not pace at all: a frame of
10 to 20 Mbit/s at 60 or 120 fps is under the 24 datagrams a burst holds (20 Mbit/s at 120 fps is ~21 KB, ~17
datagrams + 4 parity), so `send_frame_paced` sends it at once; only keyframes and frames above ~24 Mbit/s at 120 fps
are paced. The unit test `a_120_fps_stream_is_paced_inside_its_frame_budget_on_a_real_socket` (debug build, 30 KB
deltas, every one paced) measured 1.8 ms p50 / 2.2 ms p99 of sending per delta and a 360-datagram keyframe sent in
4.2 ms of the 8.3 ms interval: what a stream above ~24 Mbit/s at 120 fps costs its encoder thread. CLAUDE.md's
sentence holds as it is: 1080p120 and 1440p120 hold, 4K60 holds, 4K120 doesn't (its encode call alone is ~8 ms at
p50, the whole interval). **No change to pacing proposed.**

**The test source stalls** (not diagnosed; for the next agent or the owner): GStreamer's `pipewiresink` in provide
mode, behind the fake portal, sometimes stops delivering to our capture after one to three frames (4K120 twice,
at 1440p60 fully or partway in five of twelve runs, 1080p120 once, and always on a second capture session of
the same node), while the
PipeWire stream stays Streaming and our `process()` is no longer called. It also can't renegotiate a new size once
connected (its pipeline stops), which is why no self-test resizes the source mid-stream. Whether a compositor's
node ever leaves our capture in that state is the owner's to see (PARITY 8.2's owner check).
**It is the source's, not our capture's** (2026-12-04, the hygiene pass): the same source at 1440p60 with no Decibell
process anywhere, consumed by plain GStreamer `pipewiresrc` sessions one after another (each linked to the node by
`pw-link`: `pipewiresrc` can't autoconnect to a client's `Video/Source`, "target not found"), stopped delivering the
same way: sessions 1 to 3 got their 60 frames a second, sessions 4 to 6 not one buffer (the consumer never left
PAUSED: no buffer, no format), with a self-test run beside it; 16 later sessions on a quieter machine all streamed.
So `pipewiresink mode=provide` (GStreamer 1.28.9) stops serving a later session of its node by itself; nothing to fix
in the core. A test source that doesn't (a small PipeWire producer of our own instead of `gst-launch`) would make the
4K120 row and a resize mid-stream measurable: not built.

**The glibc malloc pin (D-26)**: `decibell-app/src/main.rs` pins `M_MMAP_THRESHOLD` at 128 KiB and `M_ARENA_MAX`
at 4; development builds skip it with `DECIBELL_MALLOC_DEFAULTS=1`. The app process alone (`measure.sh`'s
per-process row; 20 s windows):

| Scenario | Pinned: CPU % of a core, ctx switches / s, private MB | glibc's defaults |
|---|---|---|
| 1440p60 share, 20 Mbit/s, NVENC (no preview), pair 1 | 28.6, 3 935, 319 | 28.9, 3 862, 363 |
| the same, pair 2 (a rebase ran beside it) | 43.6, 2 909, 319 | 32.9, 3 496, 360 |
| Scroll #clips at 1000 px/s (`scenarios.sh gpui scroll --channel clips`), frame interval p50 / p95 / p99 ms | 6.17 / 7.86 / 8.59; 3.85 / 7.49 / 8.13 | 5.89 / 7.85 / 9.29; 3.67 / 7.22 / 7.84 |
| the same, the app's CPU and private memory (one usable window each) | 40.1 %, 146 MB | 52.9 %, 156 MB |

The pin saves ~40 MB of private memory during a share; its CPU cost is not measurable above this machine's noise
(the pairs disagree in sign). The scroll windows could not be aligned cleanly with the scroll (the owner was at the
desktop: the scenario's window activation was stopped after two pairs). **For the owner**: on a quiet desktop,
`DECIBELL_MALLOC_DEFAULTS=1` against the default for a 1440p60 share and a 30 s #clips scroll (CPU, wakeups,
private memory) before deciding whether the pin stays.

**NACKs (D-14)**: a viewer sends no NACK datagrams in a clean session (`voice-watch`, 10 s: 0 NACK datagrams, 0 keyframe requests), and none
with 2 % loss either (`voice-watch-lossy`, 20 s: 0 NACKs, 18 keyframe requests): `DELIVERY_HOLD` (25 ms) gives a
gap up and asks for a keyframe before a NACK's 40 ms timeout comes round, so the NACK path the audit read is
effectively unused (it costs nothing upstream; whether to delete it is the owner's D-14).

## 5. Open items

- **Core change described, not made: "Connection closed" right after a sign-out and sign-in in one process**
  (`r2-app`, 2026-11-28; found with `dm-e2ee-keys`, the app's log teed to a file). **Cause:** central closes the
  whole session (`manager_.leave`, `src/server/main.cpp` ~600–614: "[Security] Dropped packet - Missing or
  invalid JWT.") on any packet outside the few unauthenticated types that carries no valid JWT. The core's
  `password_login` (`crates/decibell-core/src/api/auth.rs`, `s.central = Some(client)` right after
  `client.login(…)` *sends* the request) makes the new connection the one every request uses while
  `s.token` is still `None` (cleared at sign-out; set only when the LoginRes arrives, `net/central.rs` ~352,
  a bcrypt later). A request in that window builds its packet with `s.token.as_deref() == None`, central drops
  the session, the read loop ends ("Read error: Connection reset by peer", "Central server read loop ended,
  starting reconnect"), and what was in flight fails with "Connection closed" / "Central connection closed
  before response" until the resume a reconnect later (~0.5 s). A first sign-in rarely meets it: nothing is
  mounted yet that asks; after a sign-out the views of the last session (the open conversation's peer state,
  avatars) ask as soon as the model changes. Seen 16:26:32: central's log "Session joined" → "Dropped packet -
  Missing or invalid JWT." → "Session left" for the re-signed-in account, the core's reset and reconnect, and
  `dm-e2ee-keys`' "B's keys asked of the core: Err(\"Connection closed\"); again". **The fix (core):** never send
  a JWT-requiring packet to central without a token: one helper (`fn central_sender(s: &AppState) ->
  Result<(mpsc::Sender<Vec<u8>>, String), CoreError>`: the write channel and the token, "Not signed in" as
  `ErrorKind::NotConnected` when `s.token` is `None`) used by every central request (`api/*.rs`,
  `e2ee/session.rs::send_central`, `api/devices.rs::ask_central`, the presence / avatar paths). Keeping the
  client out of `s.central` until the reply instead would break the LoginRes handler's resend and password
  fallback, which write through `s.central`. **Verify:** CLAUDE.md's whole bar; `dm-e2ee-keys` without the
  "asked again" line; no "Dropped packet" in central's log after a re-sign-in. **Done on the model side:** a
  failed peer-state request no longer holds its key (`decibell-home/src/e2ee.rs`: `failed`, asked again by the
  next `want` and at the next sign-in, a reconnect's resume included; unit test
  `a_failed_request_is_asked_again`), so the open conversation gets its answer without being reopened.

- **Core change described, not made: `decibell-audio` starts its default-device watch outside its guard**
  (`r2-app`, 2026-11-28; the core needs Electron's whole bar, so it was left alone). In
  `crates/decibell-core/src/media/mod.rs` the voice session's audio thread (`thread::Builder::new()
  .name("decibell-audio")`, ~line 360) runs `let _default_watch = default_device_watch::DefaultDeviceWatch::start(watch_tx);`
  (line 364) **before** `let outcome = std::panic::catch_unwind(…run_audio_pipeline…)` (line 371). A panic in
  `start` (off Linux it spawns the watcher thread and, on it, the OS notification probe; on Linux it returns
  `None`) unwinds out of the thread: the session stays "connected" with dead audio and no `VoiceEvent::Error`,
  and the native client's panic hook counts `decibell-audio` as a guarded thread (`decibell-panic`'s
  `CORE_GUARDED_THREADS`), so it reports a *recovered* panic that nothing recovered. **The two-line fix:**
  move that `let _default_watch = …start(watch_tx);` line into the `catch_unwind` closure, first, before
  `pipeline::run_audio_pipeline(…)` (`watch_tx` moves in with it; the guard still lives exactly as long as
  the pipeline, and is dropped by the unwind, which stops the watcher). **Verify:** CLAUDE.md's whole bar
  (Electron's typecheck, `npx napi build`, `smoke-load.cjs`, both crates' `cargo test --lib`), the native
  client's voice self-tests (`voice-join`, `voice-cues`, `voice-switch`), and on Windows the default-device
  follow (the owner: change the default output during a call, the session moves to it;
  `docs/windows-owner-checks.md`).

- **App, settings and shell (rows 9.x), what `wip/fix-app` left** (parity audit C):
  - *Select and copy fixed text*: built for the rows 9.x name (the device address, the E2EE fingerprint, the
    keybind command lines: `decibell_ui::Label::selectable(id)`, a `decibell_text::TextSelection` per label;
    drag, double / triple click, Ctrl+C from the root when no field is focused, Chromium's selection colours;
    `settings-devices-signout` selects the address). Not yet on the other `select-text` places the audit's §7
    lists (profile fields, safety numbers): one `.selectable(id)` each. Not built: the PRIMARY selection
    (X11 / Wayland middle-click paste), which Chromium also sets.
  - *Tooltips and toast wording the audit lists under rows 7.2 / 7.3 / 8.4* ("Muted by you" in the sidebar,
    the tile's glyphs, "Stream locked to …", "Has audio", "N watching"; "Couldn't do that" for a refused move)
    live in `decibell-shell/src/channels.rs`, `decibell-voice/src/{tiles,scrim}.rs` and `actions/voice.rs`: left to
    the voice rows' work, which edits those files.
  - *The X11 minimum size at a scale other than 1*: GPUI's X11 `WM_NORMAL_HINTS` minimum is in unscaled
    pixels; the client now adds the shadow margin (the visible minimum was 780 × 580 at scale 1), but at 1.5 the
    X11 minimum stays smaller than 800 × 600 logical. A GPUI patch (scale the hint) when the owner runs X11 with
    scaling.
  - *Message links* skip `external_link_target` (§1b, `window.ts` row).
  - *Number input*: the custom speed box steps with the arrow keys; Chromium's hover spin buttons and the
    wheel over the focused box are not built (quirk #26).

- **Attachment playback: what is open after the second pass** (`docs/media-design.md` §8). The captures of the cards in seven themes beside Electron pages are not made (a
  capture renders one headless frame and no picture is decoded there: a `decibell_video::Still` is what a
  capture screen would be handed, from a fixture frame uploaded into a slot); 10-bit on NVDEC / VA-API /
  D3D11VA falls to software; HDR is an unseen approximation; a video uploaded by this client has no size,
  duration or poster (`MediaProbe` has no implementor); deleting the only message of an encrypted channel
  leaves its row drawn (seen by `media-sealed` in `#vault`; the server did delete it); AMD / Intel and Windows
  unrun. The shared FFmpeg prefix needs its rebuild for VP9 on the GPU.
- **Every thread the client spawns gets a name.** `measure.sh` classes threads as own / driver / unnamed; NVIDIA's
  GL threads are unnamed, so an unnamed thread of ours would be counted with the driver's.
- **Pre-existing Electron bug found by the split's smoke test (for `main`, not fixed here)**:
  `electron/main/addon.ts` passes `e2eeLocalKey: loadOrCreateE2eeLocalKey()`, which is `null` when `safeStorage`
  is unavailable; napi-derive 2 accepts only `undefined` for an `Option` field, so `init` throws `Failed to
  convert JavaScript value Null into rust type String on InitOptions.e2eeLocalKey`. Fix: `?? undefined`.
- Core's `Cargo.lock` must be re-seeded when core's dependencies change (recipe in `CLAUDE.md`); CI checks
  `--locked`.
- **zbus features**: every crate of this client depends on the core with `default-features = false, features =
  ["zbus-async-io"]` (GPUI's own dependencies use zbus on async-io; the core's default `zbus-tokio` is the
  Electron addon's). With both on, zbus picks tokio and GPUI's D-Bus calls panic outside a tokio context: check
  `cargo tree -e features -i zbus` shows no `tokio`. `decibell_model::core::prepare` (the earlier workaround) can
  go when the app's boot is wired. Keep `blocking` at 1.6.x in the lockfile (1.7.0 keeps an idle pool thread
  waking every 500 ms).
- **Where audio could click: the 2026-11-26 audit, fixed on `wip/core-audio`** (the review log's entry of
  that date has the table: what each did at the sample level, the test that failed before, the commit). Every
  entry has a sample-exact test in `crates/decibell-core/src/media/click_tests.rs` (the real receive path, mix
  and capture chain; no step between samples larger than the talker's own slope) and is waiting for the
  owner's two-person listening test (§6). Fixed: 1 output device switch, 2 deafen / undeafen, 3 per-user
  volume, 4 microphone switch, 5 processing toggles, 6 the pull estimate across a switch, 7 the stream-audio
  lock, 9 stream audio's start / stall / catch-up, 10 the end of a talkspurt cut mid-sound (push-to-talk
  release, mute), 12 the capture path's own allocations; and three found on the way (a concealment's fade
  stepped at every frame, late packets resumed at full level after it, voice cut to trim latency was spliced).
  Shown not to click: 8 (ten lost frames, the jitter buffer's reset), 10's push-to-talk press. **Open**:
  - 11, a device open blocks the audio loop (~90 ms here, more on Bluetooth): no capture frame goes out
    meanwhile, listeners hear a gap and then a burst. Fixing it means streams owned by a thread of their own,
    which changes who produces and consumes when: the owner's decision.
  - a device whose period is over 30 ms (some Bluetooth) starves the ring until the first 2 s look at what it
    pulls, after a switch and on a fresh join alike. Taking the first observed pull at once would fix both; it
    holds the ring deeper sooner (a buffering change): proposed, not made.
  - a new microphone restarts the echo canceller (~1 s to converge; the echo path is new either way); a
    deafen toggled twice within 30 ms can meet its own leftover audio; a mono output device plays a stereo
    stream ring at half speed (pre-existing, `OutputMix`); the `aec3` crate allocates ~134 times per capture
    frame with echo cancellation or gain control on.
- **Interface sounds, the mic test and device changes are the core's** (`api::audio`, `media/{cue,mic_test,
  device_watch}.rs`; the review log has the design). Two things to know: a sound played with no voice session
  opens a stream first (91–171 ms into a null sink at load average 10, then the device's buffer; one that
  follows within 250 ms reuses it), and in voice a sound plays on the voice output device, out of voice on the
  OS default (Electron: always the default). Both are in §6 for the owner.
- Timed waits that remain in the core by decision: the 5 ms audio tick and device-clock wakeups in voice, the
  30 s server pings, the 500 ms MLS tick (could be deadline-driven), the documented hotkey polls.
  `default_device_watch` (Windows / macOS) now sleeps until the OS's notification; it polls once a second only
  if the notification can't be registered.
- **Physical key codes: done** (GPUI patch 0012, `patches/README.md`). Key events carry the platform's
  physical key (`KeyDownEvent::code`: the evdev code on Linux, the scan code on Windows) and modifier keys
  arrive with their side (`ModifiersChangedEvent::key`); `decibell_model::live::hotkeys` names them through
  the core's table (`code_of`), and the recorder (`Recorder`) and the focused fallback (`Hotkeys::key_event`)
  use that, tested under xkb's `tr` and `de` layouts. The Keybinds tab feeds the recorder (self-test
  `settings-keybinds-record` records from events built as the `de` / `tr` keymaps produce them) and the app's
  root feeds the fallback (`decibell-app/src/hotkeys.rs`, self-test `hotkeys-focused`; a key that types into
  a focused text field is the field's, `docs/electron-quirks.md` #13). Still by hand, once: record a binding
  on a real Turkish or German keyboard under Wayland, and on Windows (scan codes there were never run).
- **X11 idle reading: done** (`decibell-platform/src/idle/x11.rs`, self-test `idle-x11`; the owner's check on a real
  X11 session is in §6). Left open: under **XWayland** (the client started with `WAYLAND_DISPLAY` empty) the source
  reads Xwayland's counter, which counts only the input Xwayland receives: its own windows', plus what KWin's
  "Legacy X11 App Support" forwards (KWin 6.8 has no other path into it: `libkwin` links neither XTEST nor
  ForceScreenSaver); whether that is enough is the §6 item's question. The core's `ext-idle-notify` would be exact
  there, but it finds the compositor through the same `WAYLAND_DISPLAY`, so the choice is this counter or
  "unsupported" (never Away by idle), as before. And the MIT-SCREEN-SAVER fallback (for a server without SYNC
  `IDLETIME`: Xvfb 21.1 and Xwayland 24.1 have it, Xorg's SYNC is the same server code; Xwayland has no
  MIT-SCREEN-SAVER at all) leaves `AutoAway` its one-second re-read while Away.
- `system_idle` can only be queried, not subscribed to: auto-away is late by up to one threshold on Wayland.
  (Device changes and the mic test outside voice exist since 2026-11-26: `api::audio`.)
- **Voice receive path allocates per packet** (~5 allocations per voice packet per talking peer; the core
  follow-up measured it and left a plan in its notes: fixed datagram slots on the existing ring, peers keyed by
  the 32-byte sender id, in-place open, preallocated Opus slots). Not done; do it if voice CPU / wakeups need it.
- `media::watch_stream_add` and `events::set_stream_frame_sink` update their sets by load-clone-store: two
  concurrent writers can lose an update (found by the core follow-up's tests; production code unchanged).
- **A cached view goes stale unless it observes what it reads** (`docs/model.md` §4): GPUI re-renders a cached
  view only when that view itself is notified. (And, since GPUI patch `0014`, no longer whenever a cached
  ancestor renders: a view that relied on that by accident now shows it. None was found: every self-test passes
  with it; `voice-join`, `voice-watch`, `shell-navigate` and `idle-frames` were also run with
  `DECIBELL_VIEW_REPLAY=0`, the pin's behaviour.)
- **Stream playback, left open** (`docs/video-design.md` §0.4, §0.4a, §0.5):
  - a GPU device lost while no stream is decoded is not seen by the video hub, so the decode capabilities are
    probed again only at the next stream, Settings refresh or start (GPUI has no "device replaced" hook);
  - a stream that never got its first picture is not asked for a keyframe again on a timer (the renderer
    re-asks every second); frames that arrive gated do ask, throttled;
  - `video-vaapi` under XWayland failed once in three runs at load average 15 ("H.264 with vaapi: the picture
    differs from software decode's (13.17 of 255)", every frame decoded and presented in both runs: the two
    captures were of different frames); not reproduced alone, before or after this work. The capture, not the
    decoder, is the suspect;
  - the voice self-tests share `perf3` / `perf4` on the stack: two agents running them at once disturb each
    other;
  - `settle` in the harness waits for presents as well as draws, so it never returns while a speaking ring
    breathes (`render-cost` has its own).
- **Community server bug (for `main`, not changed here)**: the first page of the member list returns the
  requester's own `role_ids` doubled when their row is already in the page (`src/community/main.cpp`); this
  client de-duplicates on arrival.

- **Done (integrate-c)**: the message list's "today" now moves on at the next local midnight (one timer per list,
  re-armed daily; the renderer's memoised bubbles stay stale the same way, ours relabel); the chat self-tests no
  longer depend on order (`fixture::open` purges the channel's slice before seeding: `chat-rows,chat-history`).
- **Done (integrate-d): DM rows of central's two legacy refusal strings** ("This user is currently offline…", "…only
  accepts direct messages from users in their friends list.") are drawn as `DmChatPanel`'s `ErrorCard` row: a notice
  card row kind in `decibell-chat`'s `row.rs` (exact height, no actions or hover wash), asked of the list source
  (`ListSource::notice`; `DmSource` answers for our own rows with those strings). Screen `dm-refusals`, Electron
  twin `pages/dm-refusals.tsx`: 0.53–0.96 % of pixels differ in the seven themes (`dm-plain`: 0.66 %). The renderer's
  list rests ~35 px above its end on that page (it pins before the cards' rows are final); the page scrolls it
  to the end before the capture.
- **Done (integrate-d): type-to-focus with the DM call's theater on** no longer reaches the hidden composer
  (`ComposerTarget::hidden`; self-test `join-type-to-focus-hotkeys`).
- **`message_stamp` costs ~117 ns** a call, of which ~58 ns is formatting and the rest `chrono::Local`'s
  zone conversion (it re-checks `TZ` / `/etc/localtime` at most once a second per thread). Rows cache
  their labels, so it is not on the scroll path; cache the local time per message if a profile ever shows it.
- **The root's focus (integrate-d)**: GPUI calls `on_focus_lost` when the focused handle isn't in the frame just
  drawn, which is also the case for one frame after a view focuses a handle it is still building (the message
  list's inline editor focuses itself as its row is laid out): the root took the focus from it, and the edit's keys
  went to the composer (`dm-send-receive`: "timed out waiting for the edit's echo", every run). The other way round,
  a focused handle that lives on out of the tree (a closed dialog's field whose view is kept) kept the focus for
  good: keys reached no listener (GPUI dispatches only to the window's root node then: no hotkey fallback, no type
  to compose) and a later blur raised no focus-lost, since the frame's focus path was already empty
  (`join-dm-composer` after `join-status-picker`). The root now takes the focus at once when nothing is focused,
  and from a focused handle (at a focus-lost, and at start-up when the content focused something) when that
  handle still has it and still isn't in the frame drawn after it moved, checked as `root.contains(handle)`:
  `FocusHandle::contains_focused` can't tell, a handle always contains itself, and next-frame callbacks run
  before that frame draws, so the check waits two. Second cause of the first symptom:
  `decibell_text::text_field_focused` remembered the field whose `on_focus` ran last, and GPUI sends no focus
  events while the window is in the background (the event's paths are empty then), so a field focused in an
  inactive window read as not focused and type-to-focus sent its keys to the composer. It now asks the window's
  focus against every live field's handle. For the same reason a field's typing step no longer ends when the
  window goes to the background (GPUI blurs the field then; Chromium ends a typing command only on a selection
  change): `input-undo` failed whenever another window took the focus in its pause. With a modal up, a
  dropped focus (an explicit `window.blur()`, a focused control that went away) went to the root, outside the
  modal's layer, so its Esc / Enter / Tab no longer reached it: the root now gives it to the topmost open modal
  (`decibell_ui::topmost_modal`, kept by `Modal` as it opens and closes; `root-modal-blur`, r2-app).
- **Self-test harness (integrate-d)**: `TestCx::settle` waits for draws to stop; presents that run on without
  draws for 1.5 s are a present-only animation (the active tile's glow breathes while the window has the
  desktop's focus, a speaking ring) and no longer keep it waiting (the content tests failed on that whenever the
  test window got the focus). A test that could not measure returns `decibell_harness::inconclusive(reason)`
  and is reported INCONCLUSIVE, apart from passes and failures; a parent relaying a `--check` child's
  INCONCLUSIVE line is INCONCLUSIVE too. Other agents' test windows share the desktop and take its focus
  mid-measurement: `TestCx::watched_sleep` sleeps while watching the window's activation and the pointer, and the
  idle checks (kit, shell, voice, server settings) take a disturbed try again, inconclusive after three (five in
  `shell-idle`).
- **Feature `init`s register once** (r2-app, 2026-11-28): a second run of `chat-content`'s `install`, `server-settings`'
  `init` or the app's `join_features` drew a second copy of each overlay (the media menu, the fullscreen layer, the
  image viewer, both settings hosts, the avatar editor) and the voice crate's user-menu sections twice;
  `composer`'s swapped the editor registry under panes already built. Each `init` now asks
  `decibell_shell::first_registration(name)` first (`home`, `search`, `voice`, `servers` and `settings` had their
  own guard); `chat-content`'s `install` still swaps the fetcher on a second call (`features-init-twice`). Inits run
  once per process anyway (the app's boot, the capture tool): a second sign-in doesn't run them. The capture tool
  calls `registry::init_features` for the shell's `main-*` screens (their panes are the features', as in the app:
  `main-home` 0.27–0.40 %, `main-server` 0.46–0.54 % against Electron); the other screens join only.

- **Leaving a community right after joining it** (owner's side agent, 2026-11-26). Central tells every device of
  an account "you joined" (MEMBERSHIP_ADDED) a moment after a join, the joining device included; the core waits
  3 s and connects if it isn't connected, and connecting to a *public* community without an invite makes the
  account a member. A leave inside that window (or before a late push) therefore did not stick. Fixed in the
  core (`6b9de79`: `AppState::left_communities`; a push for a community this device just left or was removed
  from is ignored for 60 s, until the user joins again; unit test `a_membership_push_right_after_leaving_is_stale`).
  **Not covered, and it needs a server change**: another device of the account that was online during a join
  and a leave within that window never saw the leave (central sends no "you left"), so it connects and re-adds
  the account. Decision for the owner: a MEMBERSHIP_REMOVED push from central, or the community refusing an
  auto-join for N seconds after a leave. Electron shares the core and the race; not run there.
  **Checked live since (`wip/fix-servers`, self-test `servers-leave-rejoin`)**: after a leave by the menu nothing
  joins again for 8 s (the join's MEMBERSHIP_ADDED echo included), and a leave followed at once by a re-join through
  the invite joins and stays (`forget_leaving` clears the 60 s window; the tile and our member row are there 8 s
  later). The older note in the servers tests ("the core reconnects before it acts on the leave's answer") no longer
  applies: the leave's answer is read before the socket's close in the same read loop, so the reconnect loop sees
  `terminated`.
- **A refused auto-rejoin can't be produced on the stack**: the community tells central to drop a membership on
  every kick, ban and leave (`sync_membership_revoke`, unconditionally, also for a target that is offline), so a
  member banned while signed out is no longer listed at their next sign-in and nothing is refused. The client's
  path (pending tile dropped, "Membership revoked" toast, `request_drop_membership`) runs only when central's revoke
  was lost; it is unit-tested through the router (`events/tests.rs` `refused_joins_revocations_and_leaving`).
- **Admin actions are not in the model.** `decibell-servers`, `decibell-server-settings` and `decibell-home` call
  `decibell_core::api` directly for invites, channels, roles, bans, kick / timeout / nickname, member search and
  the audit log (each behind its own small request type). Moving them into `actions::` would give one place for
  pending state and toasts; nothing depends on it. **What Electron's administration can do that this client
  couldn't** was compared tab by tab on 2026-11-27 (`wip/fix-servers`): every action and gate exists; the
  differences found and fixed were Alt+↑ / Alt+↓ role reordering, the channel topic box typeable without Manage
  Channels (`<textarea disabled>`), ↑ / ↓ stepping in Storage's upload headroom (`type=number step=0.5 min=0`),
  Server Settings reopening on its last tab (quirk #39), and keyboard access (every hand-built control a tab stop
  with Enter / Space and the focus ring; ↑ / ↓ through the member menu, role picker, Add members, the owner picker
  and Add a role or member, the first item focused as a menu opens; ↓ opens the owner picker). Still mouse-first:
  the focus doesn't scroll a plain overflow list to the focused row (Chromium's `focus()` does), and a role row
  scrolled out of the windowed hierarchy loses the focus to the root.
- **`voice-watch` under load**: once, the child exited with SIGSEGV on its failure path in the video crate
  (conversation-integration run, load high, 53.7 pictures / s). The exit-time crash in NVIDIA's driver was fixed
  by `decibell_video::shutdown` in the quit hook (video / voice integration); check whether a failing self-test
  leaves by another path that skips it.
- **Windows batch (desktop integration)**: real implementations (owner, 2026-11-26: the native client replaces Electron
  on Windows too), written against `windows` 0.62.2 (the bindings GPUI's Windows platform uses; every call checked in
  the crate's source) and GPUI's own `gpui_windows`, compiled only by the Windows Native Check, **never run**
  (`crates/decibell-platform/src/win32.rs`, `instance.rs`):
  - single instance: the exclusive lock on `<profile>\instance.lock` (`File::try_lock`, `LockFileEx`), and a named
    pipe `\\.\pipe\decibell-<hash of the profile path>` (`CreateNamedPipeW` with `FILE_FLAG_FIRST_PIPE_INSTANCE` and
    `PIPE_REJECT_REMOTE_CLIENTS`, default DACL: only the user, administrators and SYSTEM may write) served by a thread
    blocked in `ConnectNamedPipe`; the second start opens it (`CreateFileW`, `WaitNamedPipeW` while busy), calls
    `AllowSetForegroundWindow` on the pipe server's process id (`GetNamedPipeServerProcessId`) and hands its command
    line over; the first comes forward through GPUI's `activate` (restores a minimised window, `SetForegroundWindow`);
  - `decibell://` arrives as an argument (`"%1"` in the registered command: the installer's keys are in §6); the app
    never writes the registry;
  - `--hotkey=` works as on Linux but isn't needed: press actions are `RegisterHotKey` system hotkeys in the core;
  - attention: `FlashWindowEx(FLASHW_TRAY | FLASHW_TIMERNOFG)` (until the window comes to the foreground);
  - taskbar progress: `ITaskbarList3` (`CoCreateInstance(TaskbarList)`, `HrInit`, `SetProgressState` normal / paused /
    none, `SetProgressValue` in thousandths) on the UI thread, which GPUI made an STA (`OleInitialize`);
  - window state: GPUI's `window_bounds` (`GetWindowPlacement`: the restored bounds of a maximised window), reopened on
    the monitor the saved place is on (`WindowOptions::display_id`: GPUI converts the bounds with that monitor's DPI
    and drops bounds whose centre is on another one); a place on no monitor is dropped;
  - the quit guard: `WM_CLOSE` (the title bar's close goes through GPUI's non-client handling to `WM_CLOSE`) asks
    while uploads run; downloads pause in `on_app_quit`, which GPUI also runs on `WM_ENDSESSION`;
  - screen lock → Away: `WM_WTSSESSION_CHANGE` (`WTSRegisterSessionNotification`) to a message-only window on a thread
    sleeping in `GetMessageW`; sleep / wake through GPUI's `WM_POWERBROADCAST`; idle time: `GetLastInputInfo`
    (`decibell_platform::idle`), read when `AutoAway` asks (once per threshold while active, every second while Away);
  - Copy image: GPUI writes the registered "PNG" format and, with patch `0019`, a `CF_DIB` (Paint, older Office);
  - the keyring: Credential Manager, generic credential `Decibell:url=decibell://e2ee-local-key/<profile>` (patch
    `0016`; GPUI persists it `CRED_PERSIST_LOCAL_MACHINE`, i.e. for this user on this machine).
  Most likely wrong on first contact: placement across monitors with different DPI scales (each monitor's logical
  bounds are in its own scale: the saved place is matched to a monitor by its centre in that space, GPUI checks
  again in device pixels), `SetForegroundWindow` refusals when the second start itself wasn't in the foreground
  (a start from a background process: the window then only flashes), and `ITaskbarList3` calls made before the
  taskbar button exists (a progress in the first seconds after start is lost until the next change). Known limit: the
  pipe's reads have no timeout, so a second start that connects and then hangs (not one that crashes or is killed:
  that breaks the pipe) holds later hand-overs until it exits.
  Checked without Windows: `win32.rs`, the Windows half of `instance.rs` and `idle.rs` type-check (and pass clippy)
  against `windows` 0.62.2 in a scratch crate whose copies of `windows` / `windows-core` / `windows-strings` /
  `windows-result` have their `cfg(windows)` gates removed (the recipe in the Electron hand-off's Windows notes;
  a planted type error is caught). The GPUI-facing callers (`attention`, `progress`, `session`, `window_state`) are
  read against `gpui_windows`' source only.
- **X11 (KWin) window geometry with client-side decorations is racy**: a window opened at a given size comes up with
  its visible size equal to it or 20 px smaller (the margin), depending on whether KWin learns `_GTK_FRAME_EXTENTS`
  before it maps the window (measured: 1300 → 1300, 1280 → 1260 on first starts; 1000 → 980 on some restores, also
  when coming back from a window opened maximised). `window_state` corrects a restored window once (at its first
  activation, and when it comes back from maximised), so saved sizes no longer shrink (`window-state` passes exactly,
  4 runs in a row); a first start without a saved state can still be 20 px off. The real fix belongs in `gpui_linux`
  (set the extents before mapping); not done.
- **The launcher progress is keyed to `decibell.desktop`**, the id of the window (`app_id`). On this machine that
  desktop file is the installed Electron client's, so a development build's progress (any self-test child on the
  session bus with a download running) would show on its taskbar entry; the platform's own tests use a private bus.

## 6. Needs owner

Everything left for the owner, once each, in five lists: **(a)** decisions, **(b)** listening tests, **(c)** checks
by eye and by hand on his Linux desktop, **(d)** tests that need two machines, **(e)** Windows and other GPUs.
`PARITY.md` names the item (`§6 b4`) on each row it holds; nothing here blocks the rest. Brought into this order
on 2026-12-04, after audit 2's fixes: what was answered or fixed is gone from here (the audit reports keep it).
Also his, outside these lists: the word to start the quiet-desktop run ("What to do next", step 3), and what to do
with the `Virtual-0` entries a test compositor wrote into his `~/.config/kwinoutputconfig.json` ("Tell the owner",
2026-12-04).

### (a) Decisions

Each with its finding's id, the options and the `PARITY.md` row it holds.

- **a1. Where toasts sit** (A-2 / D-21; 9.15). Toasts are drawn above every layer, centred 158 px below the
  window's top; for 5 s (20 s for "New sign-in to your account") they lie over the first controls of some
  dialogs and settings tabs, and the first click on a title-only toast only closes it: 53 of 156 measured
  placements cover a control (`docs/toast-coverage.md`), among them the "New sign-in" toast over Settings →
  Account's Change password (the action it recommends) and "Encryption unlocked" over the Go Live dialog's ✕.
  Keep; move them (Electron put them 24 px from the top, under dialogs); or shorten the 20 s.
- **a2. People hidden when streams fill the voice grid** (C-1; 7.3). Streams take the grid's slots first; when
  they fill it no person gets a tile, ourselves included, and there is no "+N more" (it counts people only);
  streams past the grid's capacity get no tile at all. At 800 × 600 that is a handful of streams. Keep, or keep a
  tile for people (and one for the streams that don't fit).
- **a3. Studio Mode's dimmed controls** (C-25's second half, D-18; 7.12, 9.5). In Studio Mode Echo Cancellation,
  Noise Suppression and Automatic Gain Control are drawn dimmed but still take clicks (saved, applied when Studio
  Mode ends); the auto-sensitivity switch is inert since the fix. Make the three inert too, or keep them live.
- **a4. "You're muted" in fullscreen without Speak** (C-35 / D-6; 7.14, 8.4). The fullscreen stream bar shows the
  bubble in a channel where you lack Speak; the user panel doesn't. Add the check there, or keep.
- **a5. What counts as clipping** (C-37; 7.15). A raw sample at full scale counts whatever the Input Volume (the
  gain is taken as at least 1), while FEATURES says "after Input Volume" and the badge advises lowering Input
  Volume; in Studio Mode the three samples are counted over a stereo frame. Keep (the converter itself clipped:
  then the tooltip should say so), or count only after Input Volume.
- **a6. A stereo sender placed to one side** (C-33; 7.13). Spatial audio processes each ear from its own input
  channel, so at hard pan most of a Studio Mode sender's far channel is lost instead of the stereo image moving.
  Keep, or fold such a sender to mono before placing it.
- **a7. Automatic input sensitivity** (C-42, C-13; 7.5). With Standard noise suppression (the default) a slammed
  door and loud typing close to the microphone open the gate (56 and 179 of 300 frames sent in the core's test,
  kept as the ignored test `a_door_and_loud_typing_never_open_it_with_standard_noise_suppression`); Enhanced
  keeps both out, and FEATURES promises that clicks and bumps stay out. Tune `TxGate::step_with_vad`'s
  thresholds (the ignored test then becomes a real one), or accept. With suppression Off, "automatic" is a level
  gate on an adaptive floor: everything above it opens it and a fan that starts after silence holds it open for
  good (measured, `auto_sensitivity_tests.rs`). Keep, say so in the switch's text, or offer automatic only with
  suppression on.
- **a8. Echo cancellation at 150 ms** (C-46; 7.4). In a simulated room an echo 20 or 60 ms late is removed by
  36–78 dB after converging; 150 ms late it is removed too, but in 2 runs of 6 it came back to about 16 dB
  removed after a few seconds, unexplained (the core's sample-locked model of the same case holds). Accept, or
  have it investigated further; a Bluetooth speaker (b3 step 2) is where such delays are real.
- **a9. Opus DTX in normal voice** (found with C-45; 7.4). The voice encoder codes a held note or a hum as
  background noise after about a second (comfort noise: DTX saves bandwidth in pauses). Music belongs in Studio
  Mode, which has no DTX. Keep, or turn DTX off in voice (more bandwidth in every pause).
- **a10. Audio streams at 44.1 kHz on Linux** (7.6). Every engine stream opens at 44,100 Hz (cpal's default on
  ALSA's pulse plugin), so on a 48 kHz device the sound is resampled twice (to 44.1 kHz by us, back to 48 by
  PipeWire). Proposal: open at 48 kHz when the device offers it. It changes what reaches the device, so it needs
  the sample-exact tests rerun at 48 kHz (the layout and rate tests already run at both rates) and b1 again.
  Yes or no.
- **a11. Stream parity and NACKs** (D-14; 8.9). Loss recovery's parity adds 20 % more datagrams on top of the
  bitrate chosen (Go Live doesn't say so), and viewers send NACKs that no sender serves (none were seen in a
  measured session, clean or at 2 % loss). Keep; fold parity into the chosen bitrate or say so in the dialog;
  drop the NACKs or serve them.
- **a12. 4K at 120 fps on Linux** (D-13; 8.2). Measured on the RTX 4080 (HANDOFF §4): 1080p120, 1440p120 and 4K60
  hold through the whole path, 4K120 doesn't (its encode takes the whole frame interval). The offered ceiling is
  4K120 (CLAUDE.md). Keep offering it, or cap at 4K60.
- **a13. The malloc pin** (D-26; 8.2). `M_MMAP_THRESHOLD` 128 KiB and `M_ARENA_MAX` 4, set before `main`, save
  about 40 MB of private memory during a 1440p60 share; the CPU it costs was below this busy machine's noise
  (HANDOFF §4). Keep or drop, after the quiet-desktop run measures it again.
- **a14. Network picture caps** (B-16; 6.6). Pictures from the network are refused over 32,768 px a side or 2²⁶
  px (64 MP): 50 MP phone photos, 60 MP cameras and 63 MP panoramas show; a 108 or 200 MP full-resolution photo
  shows its thumbnails in the list and "can't show" in the viewer. A one-colour 8192 × 8192 PNG of a few hundred
  KB still decodes to 256 MiB (two at a time). Keep, raise or lower (`decibell_attachments::picture_limits`).
- **a15. Large animations** (B-18; 6.6). A GIF or WebP over 4 MiB is never kept encoded, so each scroll back to it
  fetches the whole file again before it moves. Keep, or keep the last few shown.
- **a16. A Log Out that couldn't reach central** (A-4; 1.8). The device stays on the account's list until another
  device signs it out or 90 days pass, and the sign-in page says so. Keep, or keep a single-use token to finish
  the logout once central answers.
- **a17. A kicked member let back in** (4.11; server policy). A public community admits anyone without an invite,
  so a member kicked (not banned) can walk straight back in, and one kicked while the community's notice to
  central was lost is let back in by their next sign-in's auto-rejoin; a ban is refused. Keep (a kick isn't a ban,
  as on Discord), or have the community refuse a kicked member's invite-less join for a while.
- **a18. Role changes on the owner** (L-3; 5.6). The community accepts a role change on the owner from a member
  with Manage Roles (for roles below that member's highest); no roles editor offers it. Keep, or make the
  community refuse it.
- **a19. The leave race's second device** (4.8). A device of the account that was online during a join and a
  leave a few seconds apart never hears of the leave (central sends no "you left") and re-adds the membership
  when it connects. Needs a server change: a MEMBERSHIP_REMOVED push from central, or the community refusing an
  auto-join for N seconds after a leave (HANDOFF §5, "Leaving a community right after joining it").
- **a20. The drop target's swell** (quirk #72; 7.2). Electron swells a voice channel 3 % as a dragged member lands
  on it; GPUI can't scale an element without a patch of its transform. Worth a patch, or not.
- **a21. The active tile's glow** (4.4). Nocturne / Matinee's active server tile breathes only while the window is
  focused (capped frame rate, presenting without re-rendering) and rests unfocused; Electron's breathes always
  (~15 % of a core). Keep, breathe unfocused too (frames at idle), or not at all.
- **a22. The themes' open findings** (T-6 … T-14, `docs/audit2-themes.md`; 9.3). Matinee's slider and threshold
  tracks invisible (T-6); a stream's spinner in Matinee's accent on black (T-7); white on Pure Black's and
  Nocturne's green / red Accept and Reject (T-8); your own name cut to "…" in the user panel in voice (T-9);
  message text breaking inside words (T-10); "Decibell 0.6.8" on the sign-in page (T-11); Nocturne's info toast
  beside its warning colour (T-12); the two Pure Black themes hard to tell apart (T-13); the DARK / LIGHT badge's
  place (T-14). Each: fix or keep.
- **a23. The unwinding release profile** (9.14). Kept so the core's guarded workers recover from decoder,
  encoder and capture panics, as in Electron: +9.9 MB binary, +3.1 MB download, no startup or memory cost seen
  (`PACKAGING.md` §9.2). Confirm, or take it back (one line in `Cargo.toml`; a caught panic then ends the app).
- **a24. Shipping the native client** (9.11; `PACKAGING.md` §11). The release workflow's dry run is green (run
  46016294456: Linux tarball, AppImage and `.deb` built and checked; the Windows installer built, installed, run
  and uninstalled on the runner; nothing published). His: the tag pattern (`native-v<VER>`); the update signing
  key (`UPDATE_PUBLIC_KEY` variable + `UPDATE_SIGNING_KEY` secret, or signing by hand); the AppImage tools pinned
  as repository variables (Settings → Secrets and variables → Actions → Variables) `APPIMAGETOOL_SHA256` =
  `e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03` and `APPIMAGE_RUNTIME_SHA256` =
  `617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46` (§11 item 3); the project's licence (no
  `LICENSE` file; the LGPL needs one that allows relinking); the AUR name `decibell-native-bin`; Windows names and
  code signing while both clients ship; the re-check interval; Sentry debug-file uploads; how Electron users move
  over; macOS (Electron has it, this client doesn't); the Windows install size (99.6 MB against a quarter of
  Electron's, which nobody has measured: `PACKAGING.md` §9.5, §11 item 13).
- **a25. The recorded differences from Electron that are choices** (`docs/electron-quirks.md` #12, #13, #26–#36,
  #40–#49): among them the user menu's native-only entries with Block (#34), the mic test metering through your
  own processing (#27), Network applying a typed value on Esc (#26), the greyed Go Live presets (#48). Keep each,
  or ask for Electron's behaviour.
- **a26. Spellcheck and zoom** (Electron has them through Chromium; not built here). Build them, or not.

### (b) Listening tests

On headphones, at a normal level; "A", "B", "C" are clients in one voice channel of the local stack (or the live
servers with real accounts), each a person. A pass is a quick fade, a short gap or nothing at the moment named;
a failure is a tick, a pop, a short buzz, crackle or a cut. Every item below is measured sample for sample by the
tests its `PARITY.md` row names, and none of it has been heard by anyone.

- **b1. Voice in a channel** (7.1, 7.4, 7.7; the core's receive path and click fixes). B talking or playing steady
  speech / music, A listening:
  1. three people talking in turns for a few minutes: no crackle, word starts not clipped, speaking indicators
     and mute state right;
  2. A switches its output device while B talks (wired ↔ wired, then wired → Bluetooth): B fades out and back in.
     On Bluetooth, crackle for up to 2 s is HANDOFF §5's open item: say if you hear it;
  3. A deafens and undeafens while B talks, slowly and fast;
  4. A drags B's volume slider up and down while B talks (no zipper); A mutes B from the user menu: silent, and
     unmuted back at the slider's level;
  5. B switches microphone mid-word: the word ends softly and the new microphone starts softly (a second of A's own
     echo at B is expected while the canceller relearns);
  6. B toggles echo cancellation, gain control and noise suppression mid-word, each on and off: the level or the
     noise changes over a moment, no click;
  7. B with push to talk releases the key in a loud word, and mutes in one: the word ends in a short fade; B presses
     the key mid-sound: it fades in;
  8. A leaves while B talks: B fades out (5 ms) and the leave sound plays whole; joining, leaving, switching
     quickly and quitting: nothing hangs;
  9. once with A's output device at 44.1 kHz (a USB headset that offers only that): 1, 2 and 3 again.
- **b2. Mute and deafen** (7.8; the core's one record of both, L-7). B, talking: mutes, deafens, presses the mic
  button while deafened (it undeafens and unmutes in one step: B's panel goes from muted-and-deafened straight to
  neither, never the mic muted with the headphones on), mutes, deafens twice from two places (the panel and the
  hotkey), undeafens; then the dock's mic button, the user panel's and the mute hotkey while deafened. After each,
  A hears B exactly while B's panel shows B unmuted. Nothing about how B sounds changes.
- **b3. Echo cancellation** (7.4; C-3 … C-7, C-9, C-46). Echo cancellation on, its reference the whole system's
  output:
  1. B's voice on a headset, a game or video playing on B's speakers: A hears none of it through B's microphone.
     B changes the OS default output during the session: the new device's echo is cancelled again within a
     moment; B unplugs and replugs the speakers; B restarts PipeWire (`systemctl --user restart pipewire
     pipewire-pulse wireplumber`): the canceller falls back to Decibell's own mix at once and is back on the
     system-wide reference within 1 to 16 s. Changing the output device, the separate stream output, echo
     cancellation or Studio Mode mid-word: no dropout either way;
  2. A on laptop or desk speakers with the microphone open, B talking: B never hears their own voice come back,
     from the first sentences on; then A on a Bluetooth headset or speaker (a delay in the hundreds of ms): the
     same (a8);
  3. C-9: B on headphones with a loud game playing (the game is in the reference though it never reaches the
     microphone): does B's speech reach A dulled or ducked while the game is loud? Then decide: keep the
     whole-system reference for headphone users, or not.
- **b4. Noise suppression and automatic sensitivity** (7.4, 7.5). B in a noisy room (a fan, a keyboard): Standard,
  then Enhanced: the noise goes, the voice stays natural. B switches between Off, Standard and Enhanced
  mid-sentence (C-10, a known limitation in FEATURES 7.4: the suppressors' delays differ by 10–30 ms and the switch
  crossfades them over 20 ms): listen for a short doubling or a repeated or skipped fragment, and say whether it
  matters. With automatic sensitivity on (the default), A hears B's words from their first syllable and none of
  B's keyboard, mouse clicks or a cup put down (with Standard a slammed door and loud typing close to the
  microphone get through: a7).
- **b5. Studio Mode** (7.12; C-21, C-22, C-26). B plays music or an instrument with Studio Mode on, both on
  headphones (best between two machines): A hears it in stereo at the level sent. B switches Studio Mode on, off
  and on again while playing and once in a pause: each time a fade out, a gap of a device period or two and a fade
  in in the other format, never a click; the second "on" sounds like the first; again with A's Spatial Audio on.
  With Studio Mode saved on, B joins: the OS's microphone indicator comes on once, the STUDIO badge shows, A hears
  stereo from the start.
- **b6. Spatial audio** (7.13; C-28, C-30, C-45). A, with two or more others in the channel: each voice left, right,
  behind and at the distance placed. A drags B's node round the stage slowly while B talks, then steps it with the
  arrow keys (Shift: finer): B follows smoothly, no zipper, no click. A switches Spatial Audio on and off a few times
  while B and C talk, listening half a minute after each (best with A's output at 44.1 kHz): each voice fades out
  and comes back placed (or centred) after a short gap, at the same pitch and level. B in Studio Mode while A
  switches: the same.
- **b7. Interface sounds and push-to-talk sounds** (7.1, 7.16, 3.6). The native client and Electron 0.9.4 with the
  same settings, the same headphones: join and leave a voice channel, someone else joins and leaves, mute /
  unmute, deafen / undeafen, start and stop a stream, call and be called (ringing until answered, declined, timed
  out; under Do Not Disturb the ring is silent in both), end a call. Each sound is the same sound at the same level
  in both. Listen for a click at a sound's start or end, the ring's loop point, the ring's end (the native client
  fades it over 5 ms where Electron cuts it), a sound played while people talk (mixed into the voice output: no
  dip, voices unchanged). Push to talk and push to mute (native only): a short rising chirp at the press and a
  falling one at the release (the other way round for push to mute), at the key itself, not after the release
  delay, no louder than the join sound. Decided (2026-11-26): sounds play on Settings → Audio's voice output
  device, in voice and out of it, never on the separate stream output; outside voice a sound starts 0.1–0.2 s late
  (its output stream opens for it), accepted.
- **b8. Across a periodic key update** (7.9, 7.17; C-40). Two or three people in an MLS voice channel, B talking or
  playing steady speech / music without a pause for 16–17 minutes (B's own update comes every 15 min + (B's uid
  mod 60) × 2 s; anyone else's sooner), A listening. The privacy code in the header's tooltip changes at each
  update: at that moment, nothing at all (a failure: a gap, a burst of concealment "warble", a click). Every member
  keeps sealing with the old epoch for 500 ms after merging a commit that removes nobody, so listen to every
  talker then. Also: someone joins while B talks (no gap in B for A; the joiner hears B about half a second after
  joining, as decided), and two people join within half a second.
- **b9. Stream sound** (8.3, 8.4, 8.10; C-43, C-44, L-4, D-15, D-16). A watches B's stream with sound:
  1. A starts and stops watching, B stops and restarts the stream, one side stalls the network for half a second
     (Wi-Fi paused, a `tc netem` delay): the sound starts and returns without a click, a stall ends in a fade, no
     tick in the catch-up; the same stall while B talks: the voice comes back without a tick;
  2. "Stereo stream audio" (a panned track whose left and right differ): switched on and off mid-stream several
     times, left stays left and each switch is a fade out, a gap of a device period or two and a fade in; saved on,
     A joins and watches: stereo from the first sound, and the same in a DM call where B shares with sound;
  3. the stream volume at about a third: A leaves and joins again, switches channel and back (B streaming there),
     takes a DM call where B shares with sound: each time at the slider's level from the first second; then the
     same with Mute stream: silent each time;
  4. two streams and ducking (three or four people): B and C each Go Live with sound (different music, or a tone
     each), A watches both with ducking on at 50 %, D (or B) talks in bursts: both streams heard at once at their
     usual level; at each word both dip together within about 60 ms, stay down half a second after it and come back
     over about a third of a second, no click, zipper or pumping; stopping and restarting the watch of one mid-sound
     leaves and fades back in without a click; one stream alone as before. Two loud streams together go through the
     soft limiter (in while two or more sound, ramped over 20 ms): listen for pumping or a dulled loud passage when
     the second starts or stops, and say whether it beats the hard clip it replaces.
- **b10. Attachment playback** (6.7; `docs/media-design.md` §4: every transition a 10 ms ramp, each with a
  sample-exact test). On a music file and on one with a loud steady tone (a pop hides in music), a video and an
  audio attachment:
  1. start; and a second attachment started while the first plays (the first fades, the second starts);
  2. pause and resume, quickly and after a few seconds (after 250 ms the device stream is closed and resume opens a
     new one: a click at either end, the first syllable cut?);
  3. seek while playing (a click on the scrub bar, then dragging it back and forth) and while paused, then play;
  4. the end of a file that ends on sound;
  5. the volume dragged, wheeled, muted and unmuted while a tone plays (no zipper);
  6. an underrun: a large attachment with Settings → Network's download cap low enough to stall it (a fade out and
     back, not a stutter);
  7. the device: with a headset chosen in Settings → Audio and speakers as the system default, both kinds play in
     the headset; with "separate stream output" on, on that device; the device changed and the switch flipped while
     a tone plays: the sound leaves one device and arrives on the other after about a third of a second, no click,
     the picture doesn't stop; a device at another rate (44.1 against 48 kHz): the picture may hitch once, the sound
     arrives clean;
  8. headphones unplugged / the system's default output switched while playing, and plugged back: the new one
     starts cleanly;
  9. a channel switch, a sign-out and a quit while playing;
  10. in a voice channel: voice exactly as before, and both heard together.
- **b11. The microphone test** (9.5). Settings → Audio outside voice, Test mic with Hear myself on: you hear
  yourself as others would (after your echo cancellation, noise suppression and gain control; Electron's metered
  Chromium's own processing, quirk #27), the meter follows, the OS's microphone indicator comes on with Test mic
  and goes out when the test or the tab ends; joining voice ends the test.
- **b12. A chosen device** (7.6; ALSA `pulse:DEVICE='<node>'` routing, `3f53cd2f`, `c98b4712`). With a specific
  device chosen in Settings → Audio (not "Default"): two people hear each other on the chosen devices with no click
  when the output or the microphone is switched mid-speech; attachments play on the right device (b10 step 7);
  stream sound with "separate stream output" on goes to that device; interface sounds go to the voice output
  device, never the separate stream output.

### (c) By eye and by hand on his Linux desktop

- **c1. The four themes on his own screen** (9.3, 4.4, 6.11, 7.3, 7.14, 9.15). The capture set (`docs/captures.md`)
  is drawn headless from fixtures; on the real desktop, in Pure Black, Pure Black (OLED), Nocturne and Matinee: the
  main view, a voice channel with streams (the unified grid and the dock), Settings (every tab), a modal, the image
  viewer, a reply (the spine beside Electron's), a toast of each severity, the "You're muted" bubble over the mute
  button (it goes after 3 s). The server bar and the DM list with more communities than fit (a narrow window): the
  edge fade where tiles continue (into the bar's ground, no seam), the active tile's glow at the strip's ends, the
  focus ring (Tab onto a tile, Home, Browse, an unread-DM tile, a DM row; none after a click); a touchpad's sideways
  swipe and a tilt wheel scroll the strip. The findings to decide are a22.
- **c2. Video by eye** (6.7, 8.4). Attachments, on a film or anything with speech: lips and sound together (the
  clock's measured error is 0.14 ms; the display adds up to one refresh), no judder on a 24 fps file, the first
  picture after a seek is the one asked for, a paused video resumes without a repeated or skipped frame; a phone's
  portrait video upright in its card, in fullscreen and as its poster; a 10-bit file (HEVC Main 10, AV1 or VP9
  profile 2) with no banding the Electron client doesn't show; an HDR file (HDR10 / PQ, and HLG from a phone)
  beside the Electron client on the same SDR screen: skin and sky neither washed out nor dark, highlights rolled
  off rather than clipped, saturated colours not shifted (a fixed 1000-nit approximation: `docs/media-design.md`
  §2a; say where it differs); the controls fade in and out over a third of a second; F pressed right after moving
  the pointer onto a playing video keeps them up in fullscreen, and they fade once it has been still for 3 s
  (L-11: at the switch GPUI takes the desktop's own pointer, which a self-test can't place); a played video's poster is
  the frame it stopped on; a 4:4:4 recording plays (in software, quirk #60). Streams: the cursor hides in
  fullscreen under Wayland and XWayland; "Reconnecting…" shows with a real network drop; a 120 fps stream on a
  machine whose CPU is busy stutters at worst, never freezes.
- **c3. Go Live with a real screen** (8.1, 8.2, 8.6, 8.7). Through the KDE portal here, with NVENC: 1080p60,
  1440p120 and 4K60 (frames sent against captured in the stats); a change of the shared window's size mid-stream
  (no test source here can resize), and whether the capture ever stops taking frames from a compositor's node;
  once with `DECIBELL_ENCODER=software`; with "Take stream with me" on, a switch of channel carries the stream;
  a second client not watching sees its thumbnail at the start, 2 s later, then every 15 s.
- **c4. The desktop's file dialog** (2.1, 4.5; GPUI patch `0041`). Settings → Account → Change picture and Server
  Settings → Overview's picture, on KDE and on GNOME: the dialog's type list shows "Images" first.
- **c5. Auto-away** (2.4). KDE Wayland with "Away after" at 1 minute: Away within a few seconds of it, Online at the
  first input; the same on GNOME (Mutter's idle monitor); lock the screen: Away at once, unlock: back; sleep and
  wake: Away while asleep, back after.
- **c6. A real X11 session** (2.4, 9.13; `decibell-platform/src/idle/x11.rs`, run here only in a private Xvfb). On an
  X11 login (Plasma (X11), GNOME on Xorg, Xfce, i3, …) start the client from a terminal with `DECIBELL_LOG=info`
  and sign in:
  1. stderr shows `[idle] X11: SYNC IDLETIME alarms (<vendor> <release>): …` once auto-away is on; `ps -L -o
     tid,comm -p <pid>` lists one `x11-idle` thread; Settings → auto-away "Never" (or a sign-out) removes it within a
     second, minutes again bring it back;
  2. auto-away at 1 minute, mouse and keyboard left alone: Away after 60 s (another account sees Away once every
     device of yours is idle); the mouse moved: Online within a second;
  3. typing in another application for two minutes keeps you Online (a video player that inhibits the screen saver
     may too: such players reset the server's idle time);
  4. while idle at 1 minute, switch to 5: Online at once if idle under 5 minutes, Away at 5;
  5. lock the screen, wait, unlock: Away at once, back at unlock;
  6. an incoming call while the window is behind another: its taskbar entry asks for attention (the urgency hint);
     not under Do Not Disturb;
  7. optional, on Plasma Wayland: `WAYLAND_DISPLAY= decibell` (an X11 client under XWayland), typing in a native
     Wayland app for two minutes at a 1-minute threshold: say whether the client goes Away (Xwayland's counter sees
     only input Xwayland receives).
- **c7. `decibell://` from a browser** (9.12). With the package installed (`assets/linux/decibell.desktop`), click a
  `decibell://invite/…` link while Decibell runs: the window comes to the front (the forwarded activation token,
  patch `0018`, only a real launcher exercises) and the join dialog shows; with Decibell closed it starts and shows
  the dialog after sign-in.
- **c8. The clipboard** (6.6, 6.8). Copy image on a picture, pasted into GIMP, LibreOffice, a browser and Discord, on
  Wayland and under XWayland, and with Klipper's "Save images" on. Into the message box: Firefox's and Chromium's
  "Copy image", then Ctrl+V: a chip, not the URL (patch `0050`); Spectacle's "Copy to clipboard"; the + button's
  portal dialog; a file dragged from Dolphin.
- **c9. Downloads and the quit guard** (6.9). A large download: the task manager's progress on Decibell's entry;
  Show in folder opens the file manager with the file selected; Open launches the default application; quitting
  with an upload running asks "A file is still uploading" (Enter keeps uploading).
- **c10. Devices** (7.6). With Settings → Audio or a device menu open, plug and unplug a headset: the lists and a
  saved device's "Not connected" follow within a second; in a session on "Default", change the OS default device:
  the session follows within a moment; unplug the headset in a session: voice moves to the default.
- **c11. Global shortcuts** (7.5, 7.11). The GlobalShortcuts portal on KDE and GNOME Wayland: the confirmation
  dialog, then the bound combo with another app focused; push to talk with a game focused.
- **c12. Key labels with a second layout** (9.6). With German as a second layout, switch layouts while Settings →
  Keybinds is open: the labels follow, on Wayland and on a real X11 session.
- **c13. A suspend across midnight** (6.1; B-13). A laptop suspended before midnight and woken after it: an open
  channel's yesterday messages read "Yesterday, at …" at once (the list re-reads the date on the wake and on window
  activation; unit-tested, the real logind wake is yours).
- **c14. GIF search with the key** (6.4; spends one request of the key's quota). With
  `electron-client/resources/gifs.json` or `GIF_API_KEY`: `cd gpui-client && cargo test -p decibell-unfurl --test
  live -- --ignored klipy_or_giphy_search_for_cat --nocapture`; then in a development build with the key, the
  picker's GIFs tab, "cat": GIFs show and a pick sends its https URL.
- **c15. A real AppImage update** (9.11). About → Restart while a file uploads asks first; after the restart no
  invite link from the old start reopens; lock the screen right after Restart once: the old version is kept and the
  next start tries the update again (quirk #31).
- **c16. A real crash report** (9.14). With the release DSN: a crash, then the next start sends it; the event
  arrives in Sentry and symbolicates (`sentry-cli debug-files upload`).

### (d) Two machines

- **d1. A DM call between two networks** (3.6, 3.7). STUN and the hole punch across two real networks: clear sound
  both ways, no echo, hang up from either side; then a screen share in the call: the picture, theater and
  fullscreen, the stream's sound.
- **d2. Streams between machines** (8.3, 8.8, 8.9). A viewer hears exactly the apps the streamer picked (Only these
  / All except / All apps, changed while live) and never Decibell's own sound; in an MLS channel, a stream with
  sound while someone joins and leaves: the picture and the sound carry on; a 60 and a 120 fps share with `tc netem
  loss 2% reorder 1% duplicate 0.5%` on one side: by eye, the picture keeps moving and any freeze is short.
- **d3. The voice privacy code** (7.17). Two machines in one channel read the code to each other (the same), and see
  it change at a join, a leave and a periodic update (b8).

### (e) Windows and other GPUs

- **e1. Windows**: `docs/windows-owner-checks.md`, §0–§10 in order (the build, the self-tests, D3D11VA decode, the
  desktop services, Go Live's own source grid and its sound per app, WASAPI with the echo reference's wake-ups
  (C-8), the keyring, the measurements against Electron on the same machine), and the installer, `decibell://`, the
  shortcut's taskbar grouping, an update with its trial start and a rollback (`PACKAGING.md` §3, §6, §11).
- **e2. AMD and Intel**: encode by `crates/decibell-core/tools/verify-encoders.md` (one command per backend, Linux
  and Windows: VAAPI, AMF, Quick Sync) and a real Go Live through each; decode by `docs/video-owner-checks.md`
  (Settings → Codecs' decoder list is the probe's whole answer: copy it) (8.2, 8.4, 9.8).
