# Final verification of the landing tree (verify-final.md)

The first attempt (2026-12-06, about 02:20) was stopped on the owner's request after a few minutes. Nothing of it
is counted here; its partial logs are in `land2/attempt1-stopped/`. This is the second attempt, run from the start.

## Where, and the conditions

- **Head: `4b74d960`** ("a11: resend's doc names the dedupe as it is now (40 ms)").
  - Tree: `/home/sun/Desktop/decibell/.worktrees/land`, branch `wip/land`, 39 commits on `6e4c2dd8`.
  - It differs from `09563a24` only in `gpui-client/HANDOFF.md`.
  - The tree is clean before and after (`git status --short` empty). No source file was changed and nothing was
    committed.
- **When:** 2026-12-06, 12:43 to 14:50, the machine freshly restarted.
  - Load at the start: 1.12 / 0.78 / 0.31; during the self-test runs it stayed between 0.4 and 2.0.
  - The owner's programs were open throughout: Firefox (its content processes up to 20 % of a core), Discord,
    Steam's helper and Spotify.
  - Not running: no game (no `wineserver`), no build but mine, no other agent.
  - New pipes were 64 KiB at every check (`pipe-user-pages-soft` 16384).
- **Logs:** `~/.cache/decibell-dev/scratch/owner-review/land2/`.
- **Rules kept:**
  - Every build went through `gpui-client/tools/heavy.sh` (`--light` for `cargo check` and the core's tests).
  - Every self-test and every release test ran through `tools/selftest.sh --private-display`. Nothing ran on the
    owner's desktop.
  - Sound only on the tests' own null sinks.
  - The local stack was left up and only used, never set up, reset or seeded.

## Summary

| Step | Result |
|---|---|
| 1. Checks, clippy, tests, `win-check.sh` | All exit 0. Workspace tests **1,034 passed / 0 failed / 68 ignored**; core **654 / 0 / 14**. No new warning, no count went down. |
| 2. Test binary (no LTO) | Exit 0 |
| 3. Every self-test on the private display | **319 of 320 passed.** One failure: `chat-live`. The 7 real-desktop tests were left out by name. |
| 4. Reruns of the failure | `chat-live`: FAIL, FAIL, PASS, then 8 more runs all PASS. Intermittent; no commit of this stack is tied to it (below). |
| New or changed self-tests | The 12 whose check code changed: **3 of 3 each**. The 8 whose helper changed: 3 of 3 each. |
| 5. Release tests, updater cases ×3 | **19 passed / 0 failed**, three times |
| 6. `theme_screens`, `toast_coverage` | 1 passed each. The coverage table is identical to `docs/toast-coverage.md` (57 of 172). **It does not under-count**: every one of the 172 measurements draws exactly one frame after the census is cleared, a refresh, with no cached view reused (gdb). |
| 7. `voice-echo-room` A/B | **A (with a10) 8 of 10 passed; B (a10's code reverted) 8 of 10 passed.** A failed twice at 60 ms; B failed twice at 20 ms. At 60 ms, A removed less and less evenly than B; a lean, not proven (below). |
| 8. Cleanup | Done (end of this report) |

## Step 1: checks, clippy, tests, win-check

Script: `land2/step1-checks.sh`. Summary: `land2/step1-summary.txt`. One log per command (`land2/1a…1h-*.log`).
All builds were warm.

| # | Command | Exit | Time | Result |
|---|---|---|---|---|
| a | `cargo check --locked --workspace --all-targets` | 0 | 7 s | Finished. 4 warnings, all in `decibell-core` and all old (below). |
| b | `cargo check --locked -p decibell-app --features capture --all-targets` | 0 | 3 s | Finished, the same 4 warnings |
| c | `cargo check --locked -p decibell-app --features dev-local --all-targets` | 0 | 9 s | Finished, the same 4 |
| d | `cargo check --locked -p decibell-app --no-default-features --features ship --release --all-targets` | 0 | 20 s | Finished, the same 4 |
| e | `cargo clippy --locked --workspace --all-targets -- -D warnings` | 0 | 19 s | No lint |
| f | `cargo test --locked --workspace --no-fail-fast` | 0 | 217 s | 107 suites: **1,034 passed, 0 failed, 68 ignored** |
| g | in `crates/decibell-core`: `PKG_CONFIG_PATH=<tree>/gpui-client/vendor/ffmpeg/lib/pkgconfig cargo test --locked --lib` | 0 | 105 s | **654 passed, 0 failed, 14 ignored** |
| h | `tools/win-check.sh` | 0 | 15 s | Finished |

**Counts against the earlier runs.** No count went down.

| Head | Workspace | Core |
|---|---|---|
| `8b96259a` | 1,006 / 68 ignored | 633 / 14 ignored |
| `60b03f74` (the stack an hour before) | 1,026 / 68 | 653 / 14 |
| `4b74d960` (this run) | 1,034 / 68 | 654 / 14 |

**Warnings: none new.**
- (a) to (f): the same 4 in `decibell-core` as on `8b96259a`:
  - `start` (`capture_wlr_screencopy.rs:524`)
  - `input_stream_opt` (`pipeline.rs:882`)
  - `dst_fmt` (`encoder_linux.rs:275`)
  - `gpu_tx` (`capture_pipewire.rs:424`)
- (f) also prints the old "output filename collision … examples/bench".
- (g): the same 8 lib-test warnings as on `8b96259a`. One has moved by 9 lines, the needless `mut` in
  `pipeline.rs:3568` → `:3577`.
- (h): its warning set is identical to `8b96259a`'s and to the run an hour before.

## Step 2: the test binary

`CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto tools/heavy.sh cargo build --locked --release -p decibell-app -p decibell-model --features decibell-app/dev-local,decibell-model/local-central --bin decibell --bin decibell-headless`:
exit 0, `Finished release` in 1 m 50 s. Both binaries are dated 12:45. Log: `land2/2-build-nolto.log`.

## Step 3: every self-test once, on the private display

Script: `land2/step3-full.sh`, run 12:50:58 to 13:55:33. Log: `land2/run.log`; one log per test in `land2/logs/`.
- The names are `--selftest list`'s first words, minus the three children (`content-copy-image-child`,
  `regional-read`, `chat-geometry-child`): **327**, the same 327 as on `8b96259a`.
- **The 7 `REAL_DISPLAY` tests were left out by name**, because the wrapper would run them on the owner's desktop:
  `content-copy-image`, `composer-paste-image`, `chat-geometry`, `video-two`, `settings-keybinds-record`,
  `window-state`, `attention`.

**Result: 319 of 320 passed, 1 failed, 0 skipped, 0 inconclusive** (`== 319 passed, 1 failed: chat-live, 0
skipped, 0 inconclusive`). On `8b96259a` it was 310 of 320. Of the ten that failed or were inconclusive there,
nine passed here:
- `voice-switch` and `voice-golive-software`: T-9's breakage, now fixed (`b674d356`).
- The six "parec read only 3840 samples" tests: the recording helper was fixed (F10), and no game held pipes.
- `voice-echo-room`
- `video-vaapi`: it passed, though its known NVIDIA VA-API shim race made it INCONCLUSIVE three times on
  `8b96259a`.

### The failure, its reruns, and the cause (step 4)

**`chat-live`**
- What failed: `FAIL (10369 ms): timed out after 10 s waiting for the next older page`.
- Results:

  | When | Result |
  |---|---|
  | Full run, 13:02, after `chat-hover` | FAIL |
  | Rerun 1, 13:56, the first test after the full run | FAIL, the same line (10343 ms) |
  | Rerun 2, 14:01 | PASS (2,000 messages paged back in 5.7 s) |
  | Eight more runs to catch a failing one with logs: 3 with `DECIBELL_LOG=debug`, 5 with `DECIBELL_LOG=info` (`land2/chat-live-diag/`) | 8 × PASS |

  In all: 2 failures in 11 runs.
- What both failures share:
  - They stop at the first older page, right after `#general` opens. Its first page is identical in passing and
    failing runs: "newest page in after 40 ms, 50 rows, ids 10210..11029".
  - The paging loop then waits for `oldest_stored_id()` to drop below the first page's oldest, and nothing
    arrives in 10 s.
- The cause, read from the stack, the server data and the machine (not established):
  - No commit of this stack touches what the test exercises: not `decibell-chat`, the model's chat history or
    events, the chat API, or the servers (`git diff 6e4c2dd8..HEAD -- src proto` is empty). The only change in
    `net/community.rs` is the membership-removal logic.
  - The community database holds the history: 9,956 older messages in `#general` (read-only query), no retention
    set.
  - The machine was quiet: load about 1.3, 64 KiB pipes, no game.
  - The community paces history fetches per session (20 burst, 4 per s), which can't account for 10 s.
- So: an intermittent failure of this test or of the paging path, not caused by this stack as far as I can see.
  I could not reproduce it with logs on. It passed in the two previous full runs (2026-12-04, 2026-12-05).
- Both failures came after a long series of other tests: once mid-run, once as the first test right after the
  full run ended. Not established as the cause; worth one look by whoever next works on chat.

### The new or changed self-tests of this stack, each until it has three results

From `git diff 6e4c2dd8..HEAD` on the self-test sources. No test was added to a registry. The full run plus the
two rerun passes (`land2/rerun1/`, `rerun2/`) make the three results.

**Check code changed (12): 3 of 3 each.**

| Test | What changed | Results |
|---|---|---|
| `membership-removed-live` | round 3 (re-join inside the guard) and the throwaway's `watch-rejoin` phase (a19 F6) | PASS PASS PASS |
| `settings-new-sign-in-banner` | closes one banner with its ✕ (a1 m1) | PASS PASS PASS |
| `settings-audio-controls` | the bar's caption with suppression off (a7) | PASS PASS PASS |
| `settings-audio-clipping` | puts Input Volume back whatever happens (a5) | PASS PASS PASS |
| `shell-signout` | the version line's new source (T-11) | PASS PASS PASS |
| `shell-toast-place` | the same-frame move for side columns (F9) | PASS PASS PASS |
| `voice-devices` | every stream at 48 kHz (a10) | PASS PASS PASS |
| `voice-golive-software` | the sidebar row scrolled into view (T-9, F10) | PASS PASS PASS |
| `voice-switch` | the same | PASS PASS PASS |
| `voice-watch` | `#general` scrolled into view | PASS PASS PASS |
| `voice-grid` | "+N streams" by keyboard, Watch too (a2) | PASS PASS PASS |
| `voice-studio` | Space and Enter on the dimmed controls (a3) | PASS PASS PASS |

**A shared helper changed (8): 3 of 3 each.**
- `monitor_level` now drains `parec` while it records (F10). It is used by `voice-stream-audio`,
  `voice-stream-sound`, `voice-central-resume`, `voice-stream-menu`, `voice-fullscreen-bar` and
  `call-stream-menu`. Each passed 3 of 3, where all six failed on `8b96259a`.
- `monitor_peak` (F10) is used by `media-output-device`: 3 of 3.
- `refused_join` now reveals the sidebar row before clicking it; it is used by `voice-no-keys`: 3 of 3.

Also changed but not separately rerun:
- `join` / `join_with_mic` / `join_on_own_mic` now reveal the sidebar row before clicking it. This changes nothing
  when the row is already in view. Every voice test uses them, and every voice test passed in the full run.
- `GoLiveRig` gained a pattern environment variable whose default is the old ball.
- `golive_hw.rs` changed only in its documentation.

## Step 5: the release tests' updater cases, three times

How they were run: as the agent before did, through a wrapper passed to the self-test runner, so the cases run on
its private compositor and under its lock. The wrapper is `land2/wrap/release-e2e-updater`, recreated with
`tree=` the landing tree; it runs `python3 -I packaging/tests/release_e2e.py --binary
target-nolto/release/decibell --only updater`. Command: `tools/selftest.sh --private-display --bin <wrapper>
release-e2e-updater`.

| Run | Time | Result |
|---|---|---|
| 1 | 14:07 | **19 passed, 0 failed** (35 s) |
| 2 | 14:08 | **19 passed, 0 failed** (36 s) |
| 3 | 14:09 | **19 passed, 0 failed** (35 s) |

Logs: `land2/e2e{1,2,3}/release-e2e-updater.log`. The 19 cases include a24's three wake / retry cases.

Each run also prints one `BrokenPipeError` traceback from the fake GitHub's handler thread, between case 18 and
case 19. It comes from the fixture writing to a connection the app had closed; no case fails on it. The agent
before saw the same.

## Step 6: `theme_screens`, `toast_coverage`, and whether the coverage under-counts

Commands (through `heavy.sh`):
- `cargo test --locked -p decibell-app --features capture --test theme_screens`: exit 0, **1 passed**, 13.4 s.
- The same with `--test toast_coverage`: exit 0, **1 passed**, 8.6 s.

The coverage table (`DECIBELL_TOAST_COVERAGE` → `land2/coverage/table.md`) says "57 of 172 toast placements lie
over at least one control". It is **identical line for line** to `gpui-client/docs/toast-coverage.md`.

**The open question: does a second, non-refresh frame after the census is cleared drop a dialog's content that
lives in a cached child view?** That would happen if a later frame re-recorded the dialog's card with a later tick
on the shared clock while reusing the cached content's old layout without re-recording it.

Why it could happen at all:
- In GPUI's test mode, every update that leaves a window dirty draws it (`App::flush_effects`).
- `Window::refresh` makes the next draw a full one (`refreshing`): no cached view is reused.
- So the risk is any extra draw during `run_until_parked` after `measure()`'s `refresh`.

How I counted: no source change. I ran the `toast_coverage` test binary under gdb in batch mode. The command
file is `land2/coverage/count-frames.gdb`, the raw events `land2/coverage/gdb-events.log`. Breakpoints on:
- `probes::clear_census`, which starts a measurement;
- `Window::refresh` and `Window::draw`;
- `Window::reuse_prepaint` / `Window::reuse_paint`, where a cached view's last frame is reused;
- `probes::census_ordered`, where the measurement reads the census;
- `Toasts::push` / `Toasts::dismiss_all`.

The test passed under gdb.

**Result:** all **172 of 172** measurements have exactly **1 refresh and 1 draw** between the census being cleared
and being read, and **0 cached-view reuses** in that frame. The breakpoints do catch reuse elsewhere: 2,608 reuses
over the whole run, all in the frames drawn around a push or a dismiss, which are outside the census.

So no second frame is drawn inside any measurement, the census is exactly one full frame's layout, and **the
measurement does not under-count through the mechanism in question.**

## Step 7: `voice-echo-room` with and without a10, on a quiet machine

**The scratch worktree** (`~/.cache/decibell-dev/scratch/owner-review/no-a10`, detached at `4b74d960`).
- `git revert --no-commit 226867e6` conflicts only in two documents: `docs/FEATURES.md` and
  `gpui-client/HANDOFF.md`, with `gpui-client/PARITY.md` auto-merged.
- I kept those three documents at HEAD (`git checkout HEAD -- …`, then `git revert --quit`).
- What remains is a10's three code files reverted: `crates/decibell-core/src/media/audio_device.rs`,
  `crates/decibell-core/src/media/output_rate_tests.rs` and `gpui-client/crates/decibell-media/src/output.rs`.
  The diff equals `git diff 226867e6 226867e6~1` on them exactly (20 insertions, 222 deletions). No later commit
  touches those files, so nothing else changed.
- Setup: `vendor/{bin,ffmpeg,streams,zed}` and `assets/{twemoji,emoji-data}` linked to the main checkout's;
  `tools/fetch-gpui.sh --force` (its stamp matches the landing tree's).
- The build: the same no-LTO command with its own `CARGO_TARGET_DIR`. It was seeded by a btrfs reflink copy of the
  landing tree's finished `target-nolto`, so only crates.io dependencies were reused. Exit 0, 1 m 34 s.

**a10 is absent from B at runtime.**
- B's binary lacks a10's log strings (`(default {}Hz`), which A has 5 times.
- A read-only `pactl list short` sampler ran during A01 and B01 (`land2/echo/A01-streams.txt`, `B01-streams.txt`):
  - A01's client opened its output and input at `float32le 2ch 48000Hz`;
  - B01's opened them at `float32le 2ch 44100Hz`.

  The echo reference's loopback is 48 kHz in both.

**The runs.** `land2/step7-echo.sh`, 14:12 to 14:50, A01, B01, A02, B02 … B10. Each run is
`tools/selftest.sh --private-display --bin <A or B> voice-echo-room`. The summary is `land2/echo/summary.log`;
the logs are `land2/echo/{A,B}NN/`.
- Machine during the runs: load average (1 min) 0.89 to 2.86, no build, no game. The owner's own programs were
  the busiest, at 12 to 20 % of a core each: Firefox and its content processes, Steam's helper, Discord.
- Each cell: plays of the last 6 with ≥ 15 dB removed, and the median removed (dB). The test fails when the 20 ms
  or the 60 ms rig has fewer than 6 of 6.

| Run | Time | Load | Result | 0 ms (not judged) | 20 ms | **60 ms** | 150 ms |
|---|---|---|---|---|---|---|---|
| A01 | 14:12 | 1.57 | **FAIL** (60 ms: 5 of 6) | 4/6, 37.1 | 6/6, 52.4 | **5/6, 20.7** | 6/6, 75.7 |
| B01 | 14:14 | 1.47 | PASS | 6/6, 41.4 | 6/6, 78.5 | **6/6, 75.0** | 6/6, 77.0 |
| A02 | 14:16 | 1.12 | PASS | 3/6, 8.3 | 6/6, 31.2 | **6/6, 75.9** | 6/6, 65.5 |
| B02 | 14:18 | 0.90 | PASS | 6/6, 39.2 | 6/6, 30.8 | **6/6, 75.6** | 6/6, 23.7 |
| A03 | 14:20 | 0.91 | PASS | 2/6, 8.3 | 6/6, 77.1 | **6/6, 54.1** | 6/6, 74.6 |
| B03 | 14:22 | 1.37 | PASS | 3/6, 1.2 | 6/6, 47.6 | **6/6, 75.9** | 6/6, 75.8 |
| A04 | 14:24 | 1.22 | PASS | 3/6, 7.6 | 6/6, 71.7 | **6/6, 33.0** | 6/6, 29.8 |
| B04 | 14:25 | 0.89 | PASS | 6/6, 42.3 | 6/6, 26.6 | **6/6, 76.9** | 6/6, 75.1 |
| A05 | 14:27 | 1.37 | PASS | 4/6, 16.2 | 6/6, 76.1 | **6/6, 45.4** | 6/6, 70.0 |
| B05 | 14:29 | 1.64 | **FAIL** (20 ms: 5 of 6) | 0/6, 7.2 | 5/6, 18.6 | **6/6, 77.8** | 6/6, 41.4 |
| A06 | 14:31 | 1.65 | PASS | 2/6, 5.7 | 6/6, 21.5 | **6/6, 77.9** | 6/6, 73.9 |
| B06 | 14:33 | 2.30 | **FAIL** (20 ms: 5 of 6) | 6/6, 71.7 | 5/6, 15.7 | **6/6, 66.4** | 6/6, 78.0 |
| A07 | 14:35 | 2.86 | PASS | 3/6, 2.2 | 6/6, 66.5 | **6/6, 71.7** | 6/6, 76.8 |
| B07 | 14:37 | 1.94 | PASS | 5/6, 23.8 | 6/6, 77.7 | **6/6, 76.8** | 6/6, 78.7 |
| A08 | 14:39 | 2.71 | **FAIL** (60 ms: 4 of 6) | 0/6, −3.3 | 6/6, 56.6 | **4/6, 44.9** | 6/6, 69.7 |
| B08 | 14:41 | 1.93 | PASS | 1/6, 2.6 | 6/6, 55.2 | **6/6, 77.5** | 6/6, 62.1 |
| A09 | 14:43 | 2.71 | PASS | 2/6, 5.0 | 6/6, 33.9 | **6/6, 32.4** | 6/6, 40.0 |
| B09 | 14:45 | 2.27 | PASS | 6/6, 81.2 | 6/6, 26.5 | **6/6, 55.4** | 6/6, 78.6 |
| A10 | 14:46 | 1.62 | PASS | 2/6, 6.6 | 6/6, 53.0 | **6/6, 78.7** | 6/6, 78.5 |
| B10 | 14:48 | 2.56 | PASS | 6/6, 82.6 | 6/6, 77.1 | **6/6, 74.1** | 6/6, 70.2 |

Totals and medians:

| | A (with a10, 48 kHz) | B (without a10, 44.1 kHz) |
|---|---|---|
| Runs passed | **8 of 10** | **8 of 10** |
| Failed at | 60 ms twice (A01, A08) | 20 ms twice (B05, B06) |
| 60 ms rig: runs with 6/6 | 8 of 10 | 10 of 10 |
| 60 ms rig: plays ≥ 15 dB | 57 of 60 | 60 of 60 |
| 60 ms rig: median removed, median of runs (range) | 49.8 dB (20.7–78.7) | 75.8 dB (55.4–77.8) |
| 20 ms rig: runs with 6/6 | 10 of 10 | 8 of 10 |
| 20 ms rig: plays ≥ 15 dB | 60 of 60 | 58 of 60 |
| 20 ms rig: median removed, median of runs (range) | 54.8 dB (21.5–77.1) | 39.2 dB (15.7–78.5) |

The full run's own `voice-echo-room` (binary A) passed: 20 ms 6/6, 75.0; 60 ms 6/6, 55.5.

Two-sided permutation (Mann–Whitney) tests on the per-run medians:
- 60 ms: p ≈ 0.09, A lower. A's spread is three times B's (standard deviation 21.5 against 7.0 dB).
- 20 ms: p ≈ 0.49.
- 0 ms, the unfair rig that is not judged: p ≈ 0.04, A lower.

**What the numbers show.**
- **For the test's pass or fail they can't tell a10 from no a10.** Both binaries failed 2 of 10 runs on a quiet
  machine: A at the 60 ms rig, B at the 20 ms rig.
- So the earlier failures were not only load: here they happen at a load of 1.6 to 2.7 with no build and no game.
- At the 60 ms rig, a10 does show worse and less even removal:
  - every B run removed ≥ 55 dB at the median, and 9 of 10 runs about 66 to 78 dB;
  - A's runs spread from 21 to 79 dB, and half of them were below 50 dB;
  - both 60 ms failures were A's.
- With 10 runs a side that is a lean (p ≈ 0.09), not a proven regression. The 20 ms rig leans the other way and
  is not significant.
- Since a10 changes what is heard, this is a question for the owner's listening test (b1 at 48 kHz) and for a
  longer A/B run if he wants it settled. I would not call a10 harmless to echo cancellation from these numbers.

## Anything else noticed

- **`shell-toast-place`** still measures the toast's top **+1.0 px** off in every view, against a tolerance of
  ≤ 1 px: it passes at its limit, as on `8b96259a`. The new same-frame check reads 0.0 px off and exactly one frame
  drawn in all four column changes.
- **The KWin helper's leak:** 34 two-byte `decibell-perf-kwin-scripts-*.json` files from these runs are in
  `/run/user/1000/`. HANDOFF lists this leak as known and accepted; the files are left in place and go at logout.
- No test is newly ignored and no count went down. No new warning.

## Step 8: what was left behind

- **The local stack: up**, untouched apart from being used. `status` shows postgres, central, gaming, rust and
  design running, heartbeats 0 s ago.
- **No process of mine:** checked with `ps` for cargo, rustc, gdb, `--selftest`, `decibell-headless`, parec,
  pw-play, private `kwin_wayland --virtual` and the wrappers' `dbus-run-session`. Every background script finished.
- **No null sink and no loopback module:** `pactl list short modules`.
- **The scratch worktree** `no-a10` and its build output were removed (`rm -rf` of its `target-nolto`, then
  `git worktree remove --force`); `git worktree list` no longer shows it.
- **The landing tree:** clean at `4b74d960`. Its `target/` and `target-nolto/` were rebuilt warm, as before.
