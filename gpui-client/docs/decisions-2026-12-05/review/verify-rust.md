# Verification of `41e640aa..8b96259a` (23 commits): the Rust checks, the stack, every self-test

Independent run, 2026-12-05 20:50–22:45, in `/home/sun/Desktop/decibell/.worktrees/land` (`wip/land` at
`8b96259a`, the worktree clean before and after: no source file changed, no commit). Every build went through
`gpui-client/tools/heavy.sh` (`--light` for `cargo check` and the core's tests). Logs and scripts:
`~/.cache/decibell-dev/scratch/owner-review/verify-rust/`. **The local stack is left up** (rebuilt from this
head). Nothing else of mine is left running; no null sink is left.

## Summary

- **Step 2: everything green.** Four `cargo check`s, clippy `-D warnings`, `cargo test --workspace`
  (1,006 passed / 0 failed / 68 ignored), the core's tests (633 / 0 / 14) and `tools/win-check.sh`: exit 0 each.
  Together 1,639 passed / 82 ignored (was 1,569 / 82 on `7fa1123f`). No new warning; no test deleted or newly
  ignored.
- **Stack:** `setup` rebuilt both servers and both proto deps (central carries `MEMBERSHIP_REMOVED`); `up` and
  `status` fine.
- **Self-tests: 310 of 320 passed** on the private display (9 failed, 1 inconclusive); the 7 `REAL_DISPLAY`
  tests were left out (327 names in all). Of the 10:
  - **2 are broken by T-9 (`882855db`) and fail 3 of 3**: `voice-switch`, `voice-golive-software`. In a voice
    session the user panel is now ~40 px taller, so at the test window's 1300 × 820 (with the fresh profile's
    crash-report banner) Squad's sidebar row lies below the channel list's visible end; both tests click it
    unscrolled and the click starts nothing. Client code for the switch is unchanged; the tests need fixing (or the
    owner should know ~40 px less of the channel list shows in a session). Evidence below.
  - **6 are this machine's pipe limit, not the commits**: `voice-stream-audio`, `voice-stream-sound`,
    `voice-central-resume`, `voice-stream-menu`, `voice-fullscreen-bar`, `call-stream-menu`, all
    "parec read only 3840 samples". The user's processes hold ~1,340 pipes (a Wine game: `wineserver` alone 1,199),
    so new pipes are sometimes given 8 KiB instead of 64 KiB, and the tests' `monitor_level` helper (unchanged by
    these commits) does not read parec's pipe while it records. Reproduced exactly outside the app (below).
  - **`voice-echo-room`**: failed once (5 of 6 plays ≥ 15 dB at 20 ms and 60 ms), then passed twice: a flaky
    measurement margin; can't tie it to a9 / a10 from this.
  - **`video-vaapi`**: INCONCLUSIVE 3 of 3, the known NVIDIA VA-API shim race (HANDOFF "Known and accepted"); it
    happened to pass in the last full run.
- **All 20 new or changed self-tests passed 3 of 3** (4 new: `membership-removed-live`, `shell-toast-place`,
  `voice-spatial-studio`, `settings-new-sign-in-banner`; 16 changed).

## Step 1

`tools/heavy.sh --light tools/fetch-gpui.sh --force`: exit 0, 30 patches applied (0001 … 0053), "fetch-gpui: done".

## Step 2: the Rust checks (in `gpui-client/` unless said)

| # | Command | Exit | Result |
|---|---|---|---|
| a | `cargo check --locked --workspace --all-targets` | 0 | `Finished dev` in 25 s; 4 warnings, all in `decibell-core`, all from before the base (below) |
| b | `cargo check --locked -p decibell-app --features capture --all-targets` | 0 | `Finished dev` in 12 s |
| c | `cargo check --locked -p decibell-app --features dev-local --all-targets` | 0 | `Finished dev` in 21 s |
| d | `cargo check --locked -p decibell-app --no-default-features --features ship --release --all-targets` | 0 | `Finished release` in 20 s |
| e | `cargo clippy --locked --workspace --all-targets -- -D warnings` (heavy) | 0 | `Finished dev` in 18 s, no lint |
| f | `cargo test --locked --workspace --no-fail-fast` (heavy) | 0 | 107 suites: **1,006 passed, 0 failed, 68 ignored** (was 976 / 0 / 68 on `29e3fe03`) |
| g | in `crates/decibell-core`: `PKG_CONFIG_PATH=<worktree>/gpui-client/vendor/ffmpeg/lib/pkgconfig cargo test --locked --lib` | 0 | **633 passed, 0 failed, 14 ignored** (82 s; was 600 / 14 on `fix2`'s last landing) |
| h | `tools/win-check.sh` (heavy) | 0 | `Finished dev` in 21 s |

Core + workspace: **1,639 passed, 0 failed, 82 ignored** (was 1,569 / 82 on `7fa1123f`): no count went down.

Warnings: (a) `capture_wlr_screencopy.rs:524` unused `start`, `pipeline.rs:882` value never read,
`encoder_linux.rs:275` `dst_fmt`, `capture_pipewire.rs:424` `gpu_tx` — each line last touched long before the base
(git blame: May 2026). (g) 8 warnings in the core's lib test, the same set as `fix2/land-last3.log` had (it had 9).
(h) exactly the same warning set as `fix3/land-win-check.log` (cpal's two, `stream_counters` / `aec_loopback`
dead code on Windows, `decibell-video` / `-platform` / `-model` / `-text` dead code). The "output filename
collision … examples/bench" warning in (f) was there before too. **No new warning.**

Tests added / removed by the 23 commits: 53 `#[test]` added, 0 removed; two renamed with their meaning
(`a_steady_tone_is_coded_as_background_noise` → `a_steady_tone_is_coded_as_it_is`, `print_legacy_silence_frame_sizes`
→ `keepalives_stay_small_without_dtx`, a9); one `#[ignore]` reason reworded (the C-12 knocks test, now "kept by the
owner's decision a7"), still ignored; none newly ignored.

## Step 3: the local stack (the worktree's `tools/dev/local-stack.sh`)

- `setup` (through `heavy.sh`): exit 0, 42 s. Rebuilt: **community deps** (protoc regen: `messages.proto` changed),
  **central deps**, `bindshim.so`, **central** (30 s) and **community** (41 s); both build logs without warnings.
  The regenerated `pb/messages.pb.h` of both carry `MEMBERSHIP_REMOVED`, and so does the new `central_server`
  (`strings`). The binaries before were from 2026-11-26.
- `up`: exit 0, "stack up in 0.7 s"; postgres, central (cert sha256 `dc2ea64e…`), Daily Gaming / Rustaceans /
  Design Lab.
- `status`: everything `running`; gaming id 1, 305 members, public; rust id 2, 29 members, unlisted; design id 3,
  57 members, public; heartbeats 0 s ago. Never `reset` or `seed`. **Left up.**

## Step 4: the test binary

`CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto tools/heavy.sh cargo build --locked --release -p decibell-app -p decibell-model --features decibell-app/dev-local,decibell-model/local-central --bin decibell --bin decibell-headless`:
exit 0, `Finished release` in 1 m 55 s; `decibell` and `decibell-headless` both 21:05.

## Step 5: every self-test once, on the private display

`tools/selftest.sh --private-display --bin target-nolto/release/decibell --keep-logs …/verify-rust/logs <names>`,
21:06–22:09 (log `verify-rust/run.log`, one log per test in `verify-rust/logs/`). The names are `--selftest list`'s
first words minus the three children, exactly as `--all` builds them: **327** (323 then, plus
`content-viewer-too-large` from a14, before the base, and this range's 4 new tests, minus the renamed
`settings-new-sign-in-toast`). **The 7 `REAL_DISPLAY` tests were left out**, because the wrapper would run them on
the owner's desktop: `content-copy-image`, `composer-paste-image`, `chat-geometry`, `video-two`,
`settings-keybinds-record`, `window-state`, `attention`. (Note: the last full run did not run them on the private
display: `full4/run.log` says "(on the real display: … needs the desktop)" for each of the seven.)

**Result: 310 of 320 passed, 9 failed, 0 skipped, 1 inconclusive** ("== 310 passed, 9 failed: voice-switch
voice-golive-software voice-stream-audio voice-stream-sound voice-central-resume voice-stream-menu
voice-fullscreen-bar call-stream-menu voice-echo-room, 0 skipped, 1 inconclusive: video-vaapi").

| Test | The log's line | Reruns (step 6) | Reading |
|---|---|---|---|
| `voice-switch` | `FAIL (3229 ms): the switch didn't show within 2 s` | FAIL, FAIL | broken by T-9 (below) |
| `voice-golive-software` | `FAIL (26865 ms): timed out after 20 s waiting for the voice session with MLS ready` (its `join(&cx, SQUAD)` while live in Lounge, `selftests.rs:3388`, after every earlier step passed) | FAIL, FAIL | broken by T-9 (below) |
| `voice-stream-audio` | `FAIL (4469 ms): parec read only 3840 samples from decibell-selftest-210409.monitor` | FAIL, FAIL | the machine's pipe limit (below) |
| `voice-stream-sound` | `FAIL (11837 ms): parec read only 3840 samples from decibell_capture.monitor` | PASS, FAIL | pipe limit |
| `voice-central-resume` | `FAIL (4732 ms): parec read only 3840 samples from decibell-selftest-211901.monitor` | FAIL, FAIL | pipe limit |
| `voice-stream-menu` | `FAIL (10589 ms): parec read only 3840 samples from decibell-selftest-236971.monitor` | FAIL, FAIL | pipe limit |
| `voice-fullscreen-bar` | `FAIL (9428 ms): parec read only 3840 samples from decibell-selftest-238860.monitor` | FAIL, PASS | pipe limit |
| `call-stream-menu` | `FAIL (10514 ms): parec read only 3840 samples from decibell-selftest-239609.monitor` | FAIL, FAIL | pipe limit |
| `voice-echo-room` | `FAIL (112173 ms): echo cancellation left the echo in on a fair rig: system loopback, echo 20 ms late: removed ≥ 15 dB in only 5 of the last 6 plays; system loopback, echo 60 ms late: removed ≥ 15 dB in only 5 of the last 6 plays` | PASS, PASS | flaky margin |
| `video-vaapi` | `INCONCLUSIVE (1973 ms): … the picture of frame 27 carries barcode 23: the VA driver here is NVIDIA's NVDEC shim …` | INCONCLUSIVE, INCONCLUSIVE | known and accepted (HANDOFF) |

### `voice-switch`, `voice-golive-software`: broken by T-9 (`882855db`)

What I saw:
- Both fail at the same act: a click on Squad's sidebar row (`voice:Squad`) **while in a voice session** (in
  Lounge), deterministically (3 of 3 each). The community's log since the stack came up has **no** "perf3 joined
  voice channel voice-lounge-2" for either test: the client never asked to switch. The same row clicked **outside**
  a session works (`voice-bitrate` joins Squad that way and passed; the community logged the join).
- No commit in the range touches the switch (`channels.rs` unchanged; the model's voice actions only gained the a6
  setting). T-9 changed the user panel in a session: name / status on a row of their own, so the panel is taller,
  and the channel list's bottom padding follows the panel's measured height (`PanelHeight::list_padding`, panel +
  16 px).
- Rendered with this head (`cargo test -p decibell-app --features capture --test theme_screens` with
  `DECIBELL_THEME_SCREENS_PNG_DIR`, the same 1300 × 820 window and the same Daily Gaming sidebar, in a session):
  `verify-rust/theme-screens/main-server-nocturne.png`. The panel runs from y ≈ 624 to 794 (≈ 170 px; it was
  ≈ 130 px in the 2026-12-04 capture `~/.cache/decibell-dev/captures/final/main-server/nocturne-native.png`), and the
  list's visible end is ≈ 608. Rows there: Lounge at 518, its first member at 550, so Squad (after one member, as in
  `voice-switch`) at ≈ 584. The test's fresh profile also shows the crash-report banner, which moves everything
  down 36 px (`shell-toast-place` logs the pane's top at 143 in the test window against 107 in that render): Squad's
  centre at ≈ 620, under the list's visible end (≈ 608), where it was ≈ 40 px above it before T-9.

Reading: the tests click a row that, in a session, is now scrolled out of the list's view at this window size; the
click lands below the list and starts nothing. Not a defect in the switch. For the owner: in a voice session the
channel list now shows about one row less (T-9's trade-off; the row is reachable by scrolling). The tests need to
scroll the row into view first (or collapse a category, as `voice-member-drag` does).

### The six "parec read only 3840 samples": this machine's pipe limit

What I saw:
- All six use `streams_flows::monitor_level` (`decibell-voice/src/selftests/streams.rs:79`, also called from
  `resume.rs:268` and `stream_menu.rs:172`; none of these files changed in the range): it runs `parec` with its
  stdout piped, sleeps 1.3 s, kills it and only then reads the pipe, so it relies on the pipe holding 64 KiB.
  `test_signals::record`, which reads while it records, never failed.
- `/proc/sys/fs/pipe-user-pages-soft` is 16384; the user's processes hold ~1,340 pipes (`wineserver` 1,199,
  `Wow.exe` 351, its Chromium helpers…: the owner was playing). Fifteen new pipes made 0.5 s apart got
  `[8192, 8192, 65536, 65536, 65536, 8192, 65536, …]` bytes: over the soft limit a new pipe gets 2 pages.
- Reproduced outside the app (`verify-rust/07-parec-pipe-experiment.txt`; a null sink of my own, removed by its
  module id): parec on an idle null sink's monitor into an unread pipe for 1.3 s delivers **7,680 bytes = 3,840
  samples with an 8 KiB pipe** and 61,440 bytes = 30,720 samples with a 64 KiB one. The tests need more than 19,200.

Reading: environmental, plus a fragile helper (it should read parec's output while recording, as
`test_signals::record` does). Not caused by the 23 commits; nothing about the client. These six will keep failing at
random while the user's pipes stay near the limit.

### `voice-echo-room`

A measurement test (C-46). First run: 0 ms rig 5 of 6 (≥ 15 dB), 20 ms 5 of 6, 60 ms 5 of 6, 150 ms 6 of 6; the
20 / 60 ms rigs need 6 of 6. Then PASS, PASS. It passed in the last full run. a10 (48 kHz streams) changes the rates
in this path, but one 5-of-6 among three runs on a loaded machine (load average ≈ 6, a game running) is not
enough to call it a regression; it's a margin worth watching.

## Step 6: the reruns and the new or changed self-tests

Reruns: two more passes (22:10 and 22:21; logs `verify-rust/rerun1.log`, `rerun2.log`, per test in `rerun1/`,
`rerun2/`); results in the table above.

New or changed self-tests (from `git diff 41e640aa..8b96259a` of the self-test sources; the registry itself didn't
change), each run 3 times (the full run + 2):

| Test | Why it's on the list | Results |
|---|---|---|
| `membership-removed-live` | new (a19) | PASS PASS PASS |
| `shell-toast-place` | new (a1) | PASS PASS PASS |
| `voice-spatial-studio` | new (a6) | PASS PASS PASS |
| `settings-new-sign-in-banner` | new name and body (a1; was `settings-new-sign-in-toast`) | PASS PASS PASS |
| `content-gif` | the large-GIF check (a15) | PASS PASS PASS |
| `content-cache-bound` | the large-animation budget (a15) | PASS PASS PASS |
| `kit-toast-input` | toast at 46 px, not 158 (a1) | PASS PASS PASS |
| `settings-password` | waits for the banner, not the toast (a1) | PASS PASS PASS |
| `settings-password-wrong` | same | PASS PASS PASS |
| `settings-audio-controls` | the auto-sensitivity texts (a7) | PASS PASS PASS |
| `settings-audio-clipping` | two tooltips, 50 % / 150 % Input Volume (a5) | PASS PASS PASS |
| `shell-signout` | the sign-in page's version line (T-11) | PASS PASS PASS |
| `voice-join` | the user panel's two rows in voice (T-9) | PASS PASS PASS |
| `voice-golive-dialog` | the 4K120 note (a12) | PASS PASS PASS |
| `voice-golive-nvenc` | its log now has wire / parity / NACK counters (a11) | PASS PASS PASS |
| `voice-fullscreen-bubble` | no bubble without SPEAK (a4) | PASS PASS PASS |
| `voice-grid` | "+N streams" tile (a2) | PASS PASS PASS |
| `voice-watch-lossy` | now requires NACKs sent and filled (a11) | PASS PASS PASS |
| `voice-spatial` | the Studio override row (a6) | PASS PASS PASS |
| `voice-studio` | the three dimmed controls take no clicks (a3) | PASS PASS PASS |

Helpers changed without changing what tests check: `Peer::start` split into `start_on` (server-settings), the
throwaway accepts two new phases, `close_toasts`'s comment; `voice-spatial-restart` is a child of `voice-spatial`.

## Anything else

- `shell-toast-place` measures the toast's top **+1.0 px** off in every view (9 of 9 lines, all three runs) against a
  tolerance of ≤ 1 px: it passes at its limit; a systematic one-pixel offset, worth a look before it tips.
- The release tests (`packaging/tests/release_e2e.py`, changed by a24) are not self-tests and were not run here;
  central's own e2e suite and sanitizers are the other agent's.
- The KWin helper's 2-byte `decibell-perf-kwin-scripts-*.json` leak: 3 more in `/run/user/1000/` from these runs
  (22:08, 22:14, 22:26), left in place (HANDOFF "Known and accepted").
- After step 6, to get evidence: one `theme_screens` test build with `--features capture` (through `heavy.sh`, exit 0,
  1 passed) and the parec experiment above. No other build, no source change.
- Left behind: the stack (up, as asked). No process of mine otherwise (checked `ps`), no null sink (`pactl list short
  modules` shows none), `git status` clean.

## Stopped on the owner's request (follow-up: test repairs and the coverage measurement)

Branch `wip/review-tests` in `/home/sun/Desktop/decibell/.worktrees/land`, made from `gpui-client` (`df67d332`).
No build, test or self-test of the follow-up was started. No process of mine is running: no `cargo` / `rustc`,
no `decibell` test process, no private compositor, no `parec`, no null sink (checked with `ps` and
`pactl list short modules`). The local stack was left alone. Nothing was pushed.

**Commit:** `b1847ef1` "WIP: voice self-tests scroll a sidebar row into the list's view before clicking it …".
**It was never compiled and never run.** Nothing is left uncommitted.

- **T1** (`voice-switch`, `voice-golive-software`): code written and committed as WIP, then stopped. What it does:
  - New helpers in `crates/decibell-voice/src/selftests.rs`, beside `click_probe`:
    - `wheel`: the precise wheel step, shared with `scroll_into_view`.
    - `reveal_sidebar_row`: wheels the channel list at the row's x until the row lies between the sidebar header's
      bottom (`server-menu-button` centre + 24 px) and 8 px above the user panel's top.
    - `click_sidebar_row`.
  - Used by:
    - `join`;
    - `tones::join_with_mic` and `studio::join_on_own_mic`;
    - `check_switch`'s Squad bounds;
    - `check_watch`'s `channel:general`;
    - `gates::refused_join`.
  - Product file, instrumentation only: one dev-only probe, `"user-panel"`, on the user panel's outer div in
    `crates/decibell-shell/src/user_panel.rs`. Probes are off unless `DECIBELL_TEST_PROBES=1` and compiled out
    in `ship`.
  - Still to do:
    - build, the four checks, clippy, tests;
    - `voice-switch` and `voice-golive-software` three times each;
    - the neighbours once each. These click a sidebar row while in a session (a voice session or a DM call):
      `voice-watch` (#general), `call-voice-exclusive` (Lounge during a call), `voice-golive-software`'s
      `join(LOUNGE)` after Squad.
  - Not answered yet: the row counts at 1300 × 820 and at 800 × 600.
    - Measured so far: the in-session panel is about 170 px tall now, against about 130 px before T-9. The new
      height is from this head's `theme_screens` render, `verify-rust/theme-screens/main-server-nocturne.png`;
      the old one from the 2026-12-04 capture, `~/.cache/decibell-dev/captures/final/main-server/nocturne-native.png`.
      Channel rows are 35 px apart.
    - Arithmetic not yet checked against a picture:
      - list height = window height − 155 − 26 − panel − 8;
      - at 1300 × 820: about 14 rows before T-9 and about 12 now;
      - at 800 × 600: about 7 before and about 6 now;
      - 36 px less while the fresh profile's crash-report banner shows.
- **T2** (`monitor_level` drains parec while it runs): not started.
  - Plan: reuse the existing draining recorder `selftests/tones.rs` `Recorder` (a reader thread, as in
    `ducking.rs`) inside `selftests/streams.rs::monitor_level`.
  - Same flaw elsewhere, outside the brief: `crates/decibell-chat-content/src/media_selftests.rs::monitor_peak`
    (used by `media-output-device`) has the same undrained pattern.
  - Then run the six tests three times each, noting whether the pipe limit was exceeded at the time.
- **T3** (toast coverage): not started; only read.
  - (a) S1 can stay on the test side. GPUI's `WindowId` is a versioned slotmap key, unique within one `App`, so
    the real app (one `App` per process) can never meet a reused id. Only the measurement opens a new
    `HeadlessAppContext` per screen on one thread, so the next app's first window gets the same id and the stale
    `AREAS` entry. Fix: call `decibell_ui::clear_toast_area(window)` in `toast_coverage.rs`'s `open()`.
  - (b), (c), (d) untouched. The stale "158 px" comments are at `decibell-voice/src/selftests.rs:716` and
    `:3291` (line numbers before the WIP commit). The `open_dm(2, "perf2")` call is in
    `decibell-shell/src/selftests.rs`.
- **T4** (`voice-echo-room` ×5): not started.

## Follow-up: test repairs and the coverage measurement (resumed 2026-12-06, finished)

Branch `wip/review-tests` in `.worktrees/land`, rebased onto `gpui-client` `6acc0ac9`. Not pushed. Nothing
uncommitted. No process of mine is running and no null sink of mine is left (the `selftest.sh` / `kwin_wayland`
processes running at the end are other agents'). The stack was left up.

**Commits**
- `390abd28` T-9 (F10): voice self-tests bring a sidebar row into the list's view before clicking it.
- `68b27e8e` F10: `monitor_level` and `monitor_peak` read parec while it records.
- `6902c5a2` a1 (F9): toast coverage measured again; `shell-toast-place` checks the same-frame move for side
  columns.

**Checks** on the final tree, all exit 0:
- the four `cargo check` configurations;
- `cargo clippy --locked --workspace --all-targets -- -D warnings`;
- `cargo test --locked --workspace --no-fail-fast`: **1,006 passed, 0 failed, 68 ignored**;
- `tools/win-check.sh`;
- the `toast_coverage` measurement (`--features capture`), run twice with identical output;
- the no-LTO test binary, rebuilt after the last code change.

The core was not touched, so its own tests were not rerun.

### T1: `voice-switch` and `voice-golive-software`, broken by T-9

**Change.** In `crates/decibell-voice/src/selftests.rs`:
- `reveal_sidebar_row` wheels the channel list until the row lies between the sidebar header and 8 px above the
  user panel. It uses the same precise wheel step as `scroll_into_view`, now a shared `wheel` helper.
- `click_sidebar_row` clicks the row once it is in view.
- Both are used by `join`, `join_with_mic`, `join_on_own_mic`, voice-switch's Squad click, voice-watch's
  #general click and the gates' refused join.
- One dev-only probe was added in a product file, `"user-panel"` in `decibell-shell/src/user_panel.rs`. It is
  instrumentation only: off unless `DECIBELL_TEST_PROBES=1`, compiled out of `ship`.

**Runs.**
- `voice-switch` and `voice-golive-software`: 3 of 3 each.
- **The diagnosis is now confirmed by the test's own log:** "voice:voice-lounge-2: laid out at y 610 (36 px
  tall), outside the list's 190..615; in view after 1 wheel step". Only these two tests ever had to scroll.
- Neighbours, which click a sidebar row while in a session, passed once each: `voice-watch` (#general) and
  `call-voice-exclusive` (Lounge during a call).
- The whole voice / call group (63 names, since `join` changed): **61 of 63**. `voice-studio` failed once with
  "perf4 hears left -120.0 / -120.0 dB…" (perf4 heard nothing) and then passed 2 of 2; load average was 22–32
  from the other agents' builds. `voice-echo-room`: see T4.

**Rows visible in the sidebar during a voice session.**
- These count fully visible rows of the list: category headers, channels, and the people under a voice channel.
- The numbers are read from captures of `main-server` (in voice in Squad) at both sizes on this head. "Before
  T-9" at 1300 × 820 is the 2026-12-04 capture. "Before T-9" at 800 × 600 is arithmetic: the panel was exactly
  40 px shorter, one 32 px control row plus its 8 px gap, as both captures show.

| Window | List's visible span now | Rows now | List's visible span before T-9 | Rows before |
|---|---|---|---|---|
| 1300 × 820 (1280 × 800 content) | y 155..615 | **13** | 155..655 | **14** |
| 800 × 600 minimum | y 155..415 | **7** | 155..455 | **8** |

- **One row fewer** at both sizes.
- **First launch:** while the crash-report banner shows (until it is dismissed), the list loses 36 px more. The
  test saw 190..615.

### T2: `monitor_level` and `monitor_peak` drain parec

**Change.**
- `selftests/streams.rs::monitor_level` now records with `tones::Recorder`, which already drains the pipe on a
  thread.
- `decibell-chat-content/src/media_selftests.rs::monitor_peak` (used by `media-output-device`) drains the same
  way.

**Runs.** The six (`voice-stream-audio`, `voice-stream-sound`, `voice-central-resume`, `voice-stream-menu`,
`voice-fullscreen-bar`, `call-stream-menu`) and `media-output-device`: **3 of 3 each**.

**The pipe limit was not reached during these runs.** No `wineserver` was running and every probe pipe got
64 KiB, checked at the start of each pass.

**The fix was checked against the limit outside the app instead** (`verify-rust/09-parec-drain-experiment.txt`).
parec ran for 1.3 s into an 8 KiB pipe:

| How the pipe was read | Samples |
|---|---|
| after the kill (the old way) | 2,880 |
| as the data came (the new way) | 55,680 |

The helper needs more than 19,200.

### T3: the toast coverage

- **(a) S1, fixed on the test side.** `open()` clears the recorded area. The app can't meet a stale entry: it
  runs one `App` per process, and GPUI's window ids are versioned slotmap keys, so they are never reused.
- **(a) A second fault in the measurement, also fixed.** It counted controls laid out *under* a modal (the page
  behind a settings window or dialog). For example Home's "Add friend" appeared under every user-Settings tab at
  800 × 600.
  - The probes and the census now share a clock while a census runs (`decibell-harness/src/probes.rs`; nothing
    changes for self-tests, where no census runs).
  - Under a dialog, a settings window or the Go Live card, only what the container lays out counts.
  - Covered items are sorted, so a rerun prints the same table.
- **(b) The page and its references.**
  - `gpui-client/docs/toast-coverage.md` is rewritten: where toasts sit, method, sizes, summary, comparison with
    the old result, and the new 172-row table.
  - FEATURES' Toasts row and HANDOFF §6 (a) a1 now state what the measurement shows.
  - PARITY.md was not edited.
- **(c) `shell-toast-place`.** The member list and the DM friends rail are now toggled with a toast up. The test
  requires the toast at the new column's centre, with its top unmoved, in the one frame the toggle draws.
  - Result: 3 of 3, plus 1 on the final binary.
  - Every toggle moved the column ±130 px and the toast followed in that frame (0.0 px off, top 0.0).
- **(d)** The two "158 px" comments in `decibell-voice/src/selftests.rs` now describe where toasts sit since a1.
  The DM in `shell-toast-place` is opened as bob (uid 2).

**New coverage summary.**
- 57 of 172 placements (43 screens, 1280 × 800 and 800 × 600, a one-line and a two-line toast) lie over at least
  one control.
- What they lie over is mostly the first row of user Settings: Account's card, Appearance's first theme cards,
  Audio's input select. At 800 × 600 also Account's picture button, Privacy's "Reset keys" while the keys are
  locked, and Network's "Change…".
- Also covered: the first row of Server and Channel Settings (Members' search and filter, the role list and its
  section tabs, Audit Log's search, the channel name field, the permissions "add" target), Go Live's options panel
  (and parts of its ✕ and presets), and the top of the voice stage's first tiles.
- Never covered: a control of the kit's own dialogs, the picture editor or the join dialog. Nothing in a text
  channel or a DM.
- **Against the old result** (53 of 156): on the same 39 screens it is 52 of 156 now.
  - Toasts sit at the same height as before (1 px lower) and only moved sideways to the middle view's centre:
    120 px right over user Settings, which newly covers the four controls above; 10 px left over Server Settings,
    which is unchanged.
  - Part of the drop is the corrected method (nothing behind a modal is counted now).

**PARITY 9.15 sentence** (status: needs owner, for the cards by eye in c1):
> `kit-toast`, `kit-toast-input` (D-22 … D-24, a1: 46 px under the visible top without a shell, centred; a click
> on a title-only toast closes it and reaches nothing under it; the ✕; the same toast twice is one card; an empty
> body is no body; Tab, then Escape or Enter), `shell-toast-place` (a1: centred on each middle view 14 px below its
> header; a toast already up follows the sign-in banner, the member list and the DM friends rail in the very
> frame they change; stays put over Settings), `settings-new-sign-in-banner` (a1: new sign-ins as a notice
> banner); unit `decibell-ui` `toast::tests`, `decibell-theme` `info_is_apart_from_warning` (T-12),
> `decibell-model` toasts and `sign_in_notice_dedupes_counts_and_formats`; `tests/toast_coverage.rs` measured
> again on 2026-12-06 (`docs/toast-coverage.md`: 57 of 172 placements over a control, never a kit dialog's).
> **Owner:** HANDOFF §6 c1 (the cards by eye).

### T4: `voice-echo-room` five more times on this build: 2 passed, 3 failed

A fair rig fails if fewer than 6 of the last 6 plays have ≥ 15 dB removed. All three failures are the 60 ms rig:

| Run | Result | 60 ms rig, last 6 plays | Off | On (median / worst) | Removed at median |
|---|---|---|---|---|---|
| 1 | FAIL | ≥ 15 dB in **3 of 6** | -19.4 dB | -34.1 / -32.2 dB | 14.7 dB |
| 2 | FAIL | ≥ 15 dB in **5 of 6** | -17.6 dB | -65.8 / -24.4 dB | 48.1 dB |
| 3 | PASS | 6 of 6 | | | 39.8 dB |
| 4 | PASS | 6 of 6 | | | 20.4 dB |
| 5 | FAIL | ≥ 15 dB in **5 of 6** | -17.0 dB | -39.5 / -31.0 dB | 22.5 dB |

- In every run the 20 ms rig was 6 of 6 (37–78 dB removed) and the 150 ms rig 6 of 6 (43–77 dB).
- Together with the first verification on `8b96259a` (1 fail, 2 pass), it has failed 4 times in 8 runs since the
  23 commits; on `7fa1123f` it passed once.
- The machine was heavily loaded (load average 20–32 from other agents' builds).
- From this I can't tell whether a10 or load is the cause. It would need a run on a quiet machine, and on the
  pre-a10 build.
- The test was not changed.

### T5: T-12's colour (Nocturne's lilac info toast)

Rendered off screen with `decibell-capture`; nothing appeared on the desktop. Files in
`~/.cache/decibell-dev/scratch/owner-review/t12/`:

| File | What it shows |
|---|---|
| `scale1/toasts-main-nocturne.png` | 1300 × 820, scale 1: all four toasts (error, warning, info, success) over Daily Gaming #general in Nocturne |
| `scale1/toasts-main-{pure-black,pure-black-oled,matinee}.png` | the same screen in the other three themes |
| `scale2/toasts-main-*.png` | the same four screens at scale 2 (2600 × 1640) |
| `nocturne-four-toasts-x2.png` | the Nocturne toast stack cropped at 2×: red error, orange warning, lilac info, green success, one above the other |
| `info-toast-four-themes-x2.png` | the info toast alone at 2× in the four themes, side by side, labelled |

In `info-toast-four-themes-x2.png`, Nocturne's info toast is lilac, the Pure Black pair's is blue (their accent)
and Matinee's is plum.
