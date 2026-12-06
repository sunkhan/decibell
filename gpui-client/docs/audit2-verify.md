# Audit 2: an independent check of the most serious fixes

2026-12-04. The reviewer wrote none of these fixes and fixed nothing here. Read at `8f6885d5`, then at
`f3549919` (`refs/heads/gpui-client`, where A-15 / A-16 had landed meanwhile); line numbers are `f3549919`'s.
Paths: `K/` = `crates/decibell-core/src/`, `G/` = `gpui-client/crates/`, `C/` = `src/community/`.

**Result:** 22 rows: 13 hold, 7 hold with a caveat, 0 do not hold, 1 has a test that is not real (A-16's
owner check), 1 could not be determined (A-15). Three new defects (V-1 S2, V-2 S3, V-3 S4). The one that
matters: **V-1, introduced by A-20's commit: any refused reconnect, an expired token included, now tells
central to drop the membership.**

## How it was checked

- Every fix: its diff and the code around it, read.
- **Mutation runs**: the fix's product lines reverted or broken in this worktree (uncommitted, restored with
  `git checkout` after each), then its tests run. "caught" = the test failed with the mutation and passes without.
  Core: `cargo test --locked --lib -- <filter>` in `crates/decibell-core` through `tools/heavy.sh --light`.
  Client: `cargo test --locked -p <crate>` in `gpui-client/`.
- **Self-tests** (no-LTO build of `8f6885d5`, `tools/selftest.sh`): `voice-central-resume`,
  `voice-central-resume-stream`, `call-central-resume`, `image-cache-rest` passed once each, unmodified.
- **Not run**: from about 06:10 every self-test failed at its first drawn frame, on the unmodified build too
  (`voice-central-resume`: "timed out … waiting for server-tile:1 on screen" after "connected Daily Gaming";
  `avatar-letter-while-decoding`: "faces drawn: []"), with `LockedHint=no`. The desktop had stopped presenting
  frames (display asleep, most likely). So: no self-test with a fix reverted (the two A-20 runs with the revert
  failed at that same first step and prove nothing), and none of `shell-bar-overflow`, `server-owner-leave`,
  `voice-watch-lossy`, the device tests of A-5 / A-13. Nothing here was judged by ear.
- Side effects on the machine: core tests made and removed their own null sinks (none left: `pactl list short
  sinks`); one NVENC test encoded on the GPU; two processes of mine were stopped by PID (a unit test that spins
  for good under a mutation, below; a `kscreen-doctor --dpms show` query that never returned).

## Table

| id | verdict | evidence | what was run |
|---|---|---|---|
| A-20 | holds, with a caveat | `K/net/central.rs` sign-in → `token::adopt` then `rejoin_membership`; `K/api/servers.rs` `rejoin_locked` keeps any client it finds; `C/main.cpp:1483-1500` a token update keeps the session and its UDP key. Caveat: V-1 | core `the_auto_rejoin_keeps_what_it_finds…` caught (rejoin ignoring the client found); model `a_resume_leaves_a_connected_community_as_it_is` caught; 3 resume self-tests passed unmodified; with the revert: not determined | **V-1 fixed: core + gpui-client V-1, V-3: a reconnect refused for its token keeps the membership; a join's replaced loop never touches the new session; the switch unit-tested: core: a unit test of A-20's switch (a sign-in keeps a live community, hands it the token, connects only the missing one)**
| A-13 | holds | `K/net/community.rs:441-530` (one loop, `connect_failed` per attempt, stops on `CERT_MISMATCH`), `K/api/servers.rs` `retry_community` | core test above (first try at once, back-off, `retry_now`) passes; model `a_community_unreachable_at_sign_in_says_why` caught |
| A-1 | holds | `G/decibell-model/src/stores/connections.rs` `reset_for_logout`; `events/auth.rs` sets Connected at sign-in | model `a_sign_out_while_reconnecting_leaves_no_banner` caught |
| A-5 | holds, with a caveat | `K/net/central.rs` loop returns on `CERT_MISMATCH:` and `retry_now` restarts it; model `events/connection.rs:connect_failed` | model `centrals_changed_certificate_while_signed_in` caught. The core half has no unit test; its device test was not run | **Core half unit-tested: core: a unit test of A-5's core half (central's loop stops on a changed certificate, keeps trying a server that is down)**
| A-6 / D-25 / B-10 | holds | `G/decibell-common/src/image_cache.rs:271` (`hold`), `:334` (an entry with a user is skipped); GPUI carries the state through replays (`vendor/gpui-src/crates/gpui/src/window.rs:4601,4688,1281`) | eviction made to ignore users: 2 unit tests fail and `single_oversized_image_stays_resident_until_replaced` spins for good (stopped by PID); unmodified: 8 unit + 2 pixel tests pass; `image-cache-rest` passed |
| A-15 | could not determine | landed after this check began; read only (`G/decibell-ui/src/scroll/strip.rs`: frames requested only while animating, `:358`) | `strip` unit tests pass (geometry only); `shell-bar-overflow` not runnable |
| A-16 | fix holds by reading; **its unit test's owner check is not real** | guard `G/decibell-model/src/actions/servers.rs:170`, menu `.when(!owner, …)` in `decibell-shell/src/channels.rs` | `a_leave_settles_on_the_communitys_answer` **passes with the guard removed**; `server-owner-leave` not runnable | **Made real: gpui-client: A-16's owner check is a real test (a stand-in records what is sent)** (fails with the guard removed)
| C-20, C-27 | holds | tests only | `ILD_FLOOR` 0.14 → 0.14001: 3 spatial tests fail; limiter `KNEE` 0.85 → 0.8501 and gate tail 3 → 2: the Studio tests fail |
| C-3 | holds | the moved section 1b is line for line the removed one (`6c3cb634`) | `aec_tests` pass (6); not mutated |
| C-12 | holds, with a caveat | a test; its ignored case is the open finding C-42; the self-test half is not done (as its line says) | `auto_sensitivity_tests`: 3 pass, 1 ignored |
| C-40 | holds | `K/e2ee/group.rs:313-316`, `K/media/frame_crypto.rs:351,407,422` | grace removed: 5 of 8 fail; receivers without `older`: `two_commits_inside_one_grace_lose_nothing` fails; a removal given the grace: `a_removal_switches_sealing_at_once…` fails |
| C-21 | holds, with a caveat | `K/media/peer.rs:263` (`layout_step`), `K/media/pipeline.rs:1007` (the talker's arm) | see below: the Studio test passes without the listener's fix. **Answered in `wip/fix2-voice-core-2`:** every line of the switch fails a test when removed (a lost closing frame fails `layout_step` switching at once with a step of 0.13; no closing frame fails without `format_ends`; a change during concealment fails without `conceal_out`, and found the conceal frame stepping up from the concealment's level: fixed); the talker's half is `pipeline::studio_switch`, called by the loop and the tests |
| C-28 | holds | `K/media/peer.rs:263` | `layout_step` made to switch at once: `switching_spatial_audio_is_clean` and `a_layout_switch_waits_only_for_the_fade` fail |
| C-4 … C-7, C-15 | holds | `K/media/aec_reference.rs:327-357` (lookup on a helper thread, plans by generation), `:388-440` (tick), `stop_detached` | `aec_reference_tests` (5), `aec_loopback` tests (7) pass on null sinks; not mutated; what is heard is the owner's |
| D-15 | holds | `K/media/pipeline.rs:2574-2652` | ducker stepped once per stream: the reference test fails; limiter off: 3 fail; one stream stays bit-exact against the frozen drain |
| D-8, D-10, D-11 | holds | `K/media/video_recv.rs:112-158,198`; `K/media/video_receiver.rs:784,861,990` | each reverted alone: its 2 tests fail, the others pass |
| D-2 | holds, with a caveat | `K/media/capture.rs:162,210,228`; `K/media/encoder_linux.rs:1193-1262` | free made a no-op: the NVENC test fails (by its accounting). On this machine NVENC kept 0 of 120 frames, so the kept-frame path ran only in `shared_bytes_outlive_their_raw_pixels` |
| D-9 | holds | `K/media/frame_crypto.rs:659-690`; `K/media/video_pipeline.rs:249-272` | buffer not kept: `a_steady_sealed_stream_allocates_nothing_to_seal` fails; byte-identity test passes |
| D-12 | holds | `cargo tree -e features -p decibell-app --no-default-features --features ship -i decibell-core`: no `media-impair`; with `dev-local`: present; const assert in `G/decibell-app/src/lib.rs` | the feature graph; `voice-watch-lossy` not runnable |
| B-16 | holds, with a caveat | `G/decibell-attachments/src/picture_limits.rs:38-40,221` | pixel check disabled: `a_bomb_is_refused_from_its_header_in_every_format` and `a_picture_over_the_caps_is_the_failed_state` fail. Caveats below (V-2) |
| B-15 | holds | `G/decibell-chat-content/src/pictures/mod.rs:564` | cancel freeing a running decode's slot: 2 tests fail |
| B-4 | holds, with a caveat | `K/e2ee/channel_keys.rs:958-981` | ordering removed: 3 tests fail. Caveat below | **Caveat fixed: core B-4: seal a rotated key ahead only to members the community lists as viewers now**

## New defects

### V-1 (S2): a reconnect refused for its token drops the membership at central **Fixed: core + gpui-client V-1, V-3: a reconnect refused for its token keeps the membership; a join's replaced loop never touches the new session**
Introduced by `800cb7c9` (A-20). `G/decibell-model/src/events/servers.rs:86-88`: a refused answer with
`rejoin` set removes the tile, calls `request_drop_membership` and toasts "Membership revoked", **without
reading `error_code`**. `rejoin` is set on every connection of the core's own, every reconnect included
(`K/net/community.rs:494,663`); before, only a sign-in's pending auto-rejoin took this path, and a refused
reconnect gave "Couldn't join server". The community refuses with `"auth"`, not `"not_member"` / `"banned"`,
for a token that doesn't verify or has expired, a signed-out device, a database it can't open, a failed
membership write (`C/main.cpp:1271,1283,1292,1302,1371`). Central deletes the row for any signed-in asker
(`src/server/main.cpp:1974-1980`).

Shown: a temporary model test (not committed) delivering `ConnectionLost` then a refusal with `error_code =
"auth"`, `rejoin = true` gets `[(Error, "Membership revoked", "You're no longer a member of Daily Gaming.")]`.

The sequence that reaches it, read, not reproduced: the machine sleeps past the token's 24 h (the 6-hourly
renewal's timer doesn't run in suspend). On waking both links are dead. The community's loop reads the token
before it connects (`K/net/community.rs:474`); if central's resume hasn't answered yet, that token is the
expired one, the community answers "Invalid token.", and by the time the model handles it central is back, so
the drop is sent with the fresh token and the membership is gone for good. The sign-in's memberships don't
repair it: `rejoin_locked` keeps the reconnecting client it finds. Also reached by a community restarted
with a broken database, for every member who reconnects. The model test
`a_refused_reconnect_reads_as_a_revoked_membership` asserts the behaviour with `not_member` only.

### V-2 (S3): the server bar's pictures still skip the picture caps (part of B-16, known) **Fixed: gpui-client server bar: a community's picture goes through the network picture bound**
`G/decibell-shell/src/server_bar.rs:218-231` builds a `gpui::Image` from a community's data URL with no header
check, so GPUI decodes it with the `image` crate's defaults (512 MiB, no side cap). B-16's line says so; A-15's
commit rewrote much of that file and left it. Every member's client draws it.

### V-3 (S4, read only, not reproduced): a join racing the core's own connect loop **Fixed: core + gpui-client V-1, V-3: a reconnect refused for its token keeps the membership; a join's replaced loop never touches the new session** (ordered by a seam in core test `a_join_that_replaces_a_connecting_client_wins_the_race`)
`connect_with_invite` sets a non-live client aside without stopping its loop (`K/api/servers.rs:560`). If that
loop connects while the client is out of the map, it finds none (`K/net/community.rs:505`), its connection is
dropped, and its router, never stored and so never aborted, ends. If the join has put its new client in by
then, the router finds it and starts a reconnect for it (`:1395`): `connection_lost` for a healthy community
and a second connection that replaces the first, whose router then does the same. The window is a few task
wake-ups wide.

## Rows that are not a clean "holds"

**A-20.** The claim holds; V-1 came with it. The switch itself (`central.rs` calling `adopt` and
`rejoin_membership`) is covered only by the self-tests, which passed unmodified and could not be run reverted.
Still gets through, as before: a blip that also drops the community's own link ends voice there.

**A-5.** Only the model's half is under a unit test.

**A-16.** The last lines of `a_leave_settles_on_the_communitys_answer` (`events/tests.rs:742-746`) claim "the
owner's leave is never sent: nothing starts". With `if model.is_owner(server, cx)` replaced by `if false && …`
the test still passes: with no core the send fails inside the same update and clears `leaving`. The rest of
the test (refused, unsendable, accepted) does test the settling.

**C-12.** `a_door_and_loud_typing_never_open_it_with_standard_noise_suppression` is ignored: C-42 is open.

**C-21.** Three things, measured with `switching_studio_mode_is_clean_at_the_listener`:
1. It passes with `layout_step` switching at once, and with the `format_ends` fade and `conceal_out`
   (`pipeline.rs:2005,2093,2219`) removed: the talker's closing frame alone makes the listener clean.
2. With that closing frame dropped in the harness (a lost packet), the unmodified product still passes, and
   `layout_step` switching at once then fails with a step of 0.110 against 0.0055. So the listener's wait does
   protect a lost closing frame, but no committed test says so; `format_ends` and `conceal_out` have no test
   that fails without them.
3. The talker's half is `Talker::switch_studio` (`layout_click_tests.rs:207`), a copy of the loop's
   `SetStudioMode` arm (`pipeline.rs:1007`) sharing only `talkspurt_end_frame`. Deleting the arm's lines would
   fail nothing.

**D-2.** Invariants: (1) each `share_raw` pointer is released exactly once: the only caller hands it to
`av_buffer_create` at once, releases it itself if that fails, and every later exit unrefs `guard_buf`
(`encoder_linux.rs:1193-1262`); (2) the bytes don't move or change while shared: writing needs `Arc::get_mut`
(`capture.rs:125,254`), the pool takes back only an `Arc` it holds alone (`:162-185`), nothing makes a `Weak`
to a store, and the encoder thread only reads its kept frame; (3) two last holders releasing at once on two
threads can both see a count of 2: the buffer is then freed instead of pooled, which is safe. Caveat as in the
table: FFmpeg keeping a frame was never seen here.

**D-9, C-40 (crypto, both hold).** D-9: the nonce is still salt ‖ frame id, one per frame under one key; a
frame that can't be sealed leaves the buffer empty and nothing is sent; no unsafe code. C-40: (1) a commit
that takes anyone out never gets the grace: membership before ⊆ after, by leaf place, uid and signature key
(`group.rs:313-316`), on both merge paths; (2) the grace seals only with the epoch right before the new one
(`frame_crypto.rs:351-357`), and any later rotation clears it; (3) nonces can't repeat across the two epochs'
keys (one process-wide counter); (4) receivers accept two past epochs for 2 s each, so a removed member's
packets under an epoch it held are accepted up to 2 s after it was retired, as one epoch was before. Stated
cost, not tested here: a newcomer opens nothing a member seals for 500 ms after that member's merge; with D-8
a keyframe sent to it inside that time counts as lost and is asked for again.

**B-16.** (1) V-2. (2) The cap is 2²⁶ px and 256 MiB a decode (`picture_limits.rs:38-40`): an 8192 × 8192 PNG
of one colour, a few hundred KB, is inside it and still decodes to 256 MiB, two at a time (B-15). The bound
is half the old one, not small. (3) Photos over 67 MP that decoded before (e.g. 108 MP as RGB8, 324 MiB) are
now refused in the viewer.

**B-4.** The members sealed to "ahead" are whoever posted or was answered in the last 15 minutes
(`channel_keys.rs:958-963`), not checked against who may still view the channel. A rotation is due exactly
when someone was removed, so the removed member, if they posted lately, is sealed the new epoch's key and the
blob is sent. What stops it is the community: it stores a blob only for a member with VIEW
(`C/main.cpp:1941-1943`). The client already trusts the community for the viewers' list, so nothing new is
trusted, but it is the one place a key is sealed for someone the community didn't just name.

## Could not check
- Any self-test with its fix reverted; `shell-bar-overflow`, `server-owner-leave`, `voice-watch-lossy`, the
  device tests of A-5 and A-13 (the desktop stopped presenting frames).
- Anything audible (C-21, C-28, C-4 … C-7, D-15, C-40): the owner's listening tests.
- V-1's timing on a real suspend, and V-3: read, not reproduced.
- AMD / Intel and Windows paths.

## The loose ends (L-1 … L-14; `wip/fix2-last`, 2026-12-04)

What the fix agents reported and could not follow up. Self-tests on the private display
(`DECIBELL_SELFTEST_DISPLAY=private tools/selftest.sh`) with no-LTO builds of the branch; "before" is the
head `4f1b67fe`'s build.

- **L-1, nickname echo timeouts** (`members-nickname` 1 of 2, `roles-manage-each-other` 1 of 4). **Fixed: The root
  gives the focus back to a field shown again before the frame that draws it.** Neither the community nor the
  model lost an echo: in both logs the editor was open and not saving, with no toast, so the save never went out.
  The field had no keyboard: the root's focus recovery (`G/decibell-app/src/root.rs`) checks two frames after a
  focused element leaves the tree whether its handle is still focused and undrawn, reading the frame drawn last; the
  nickname editor closes on its echo and the test reopens it at once, and focusing the handle that still has the
  focus moves nothing, so a check landing between the reopen and the frame that draws the field gave the focus to
  the dialog. Not reproduced by 20 + 20 runs of the two tests before the fix (the window is about one frame
  interval against the test's 50 ms poll); reproduced every time (3 of 3) by `root-focus-reopen`, which times the
  reopen on the frames, and passing 3 of 3 with the fix; the two tests then 20 of 20 each, and they now check the
  field has the focus before typing.
- **L-2, tests that failed only on the private display.** **Fixed: people-profile and invite-manage-live run on
  the private display; attention's reason for the real one.** `people-profile` and `invite-manage-live` took
  `WAYLAND_DISPLAY` away from their app (XWayland, for the X11 clipboard); the private compositor has no X server,
  so GPUI ran headless and drew nothing. They keep Wayland where there is no X server: 3 of 3 each on the private
  display, out of `REAL_DISPLAY`. `attention` stays on the real display (**Not fixed: needs input the private
  display can't give**): KWin gave the ringing window the focus although another window had it (this test's own,
  then a holder under another app id); the private compositor has no input devices, so no window there is ever
  used, and KWin grants an activation request unless the focused window was used more recently (its rule as
  read, not checked in KWin's source).
- **L-3, role menus offering what the community refuses.** **Fixed: The roles editors offer exactly the role
  changes the community accepts.** `C/main.cpp` MEMBER_ROLES_UPDATE: an added role below the actor's highest and
  with no permission the actor lacks, a removed one below the actor's highest. Unit test over 120 cases against
  that rule; `roles-grant-limits` 3 of 3 (the member menu, Server Settings → Members' picker, a role's Add members,
  and the community's answers). Left for the owner: the community accepts role changes on the owner, which no
  editor offers.
- **L-4, saved playback values and a new engine.** **Fixed: The stream volume and its mute reach every new voice
  engine.** Of stream volume, stream mute, ducking and its amount, per-user volume and local mute, the separate
  stream output and its device, and the spatial positions, the stream volume and its mute (kept by the voice view,
  never re-sent) did not reach a new session, a rejoin or a DM call; the rest did; a second watched stream needs
  none (one mix and one gain for all). A model test per value (`G/decibell-model/src/live/playback_tests.rs`; the
  two stream ones fail without the fix); the gain's effect sample for sample (`K/media/stream_mix_tests.rs`). On
  the owner's listening list (HANDOFF §6).
- **L-5, the stack tests on the desktop's devices.** **Fixed: the stack tests' voice engines on a null sink of the
  test's, under the self-tests' guard.** A script that starts an engine gets `audio-devices <sink>` and
  `DECIBELL_CUE_SINK`; without a test sink it is refused (the test panics). Run once: `stack_live` 8 of 8 with the
  guard clean (3 voice / call tests); `stack.rs` 3 of 5, its voice test clean, the two failures asserting Daily
  Gaming's member count of 298, which the stack no longer has (not audio); `stack_chat` 6 of 7 (no engine there; the failure counts queued sends, not audio).
- **L-6, the 120 fps pacing test under load.** **Fixed: decibell-core VideoSender: a test-only clock for the
  pacing; the 120 fps and 60 fps pacing tests on it.** 20 of 20 beside a release build of the core (load average 12.9); the 60 fps keyframe test moved too.
- **L-7, the mic button's two core calls.** **Fixed: The mic button while deafened is one change of the core's
  record, one announcement.** The order no longer mattered for the record, but each call announced its state after
  releasing the lock: "muted, not deafened" in between, and sometimes last (`voice-mute` 1 of 20 before, timed out
  waiting for the unmute). One call, one announcement; `voice-mute` (now pressing the button while deafened from the
  dock, the user panel and the hotkey) 20 of 20, one change of the shown state per press.
- **L-8, `avatar-letter-while-decoding` failing after its fix** (the full run of `4f1b67fe`: "the first frame
  after it showed again drew ["picture"]"). **Fixed: avatar-letter-while-decoding reads every render's face; it
  runs on the private display.** Not a regression of A-7 and not a picture that survived the hide: the test
  checks the cache dropped it (it had), and GPUI's decode is always asynchronous (`CachedLoad`: the first use
  returns nothing), so the first render after the show can only draw the letter. The test sampled the avatar's
  probe (the last render's face) after each frame, and missed the letter when two frames came between two
  samples: the full run had the machine loaded (it ran on the real display, beside builds), and on the private
  display, where frames come at once, the old test failed 4 of 5 while drawing the letter every time. The probe now
  keeps every render's face in order (`probes::text_each` / `take_history`); 10 of 10 on the private display,
  out of `REAL_DISPLAY`.
- **L-9, `chat-geometry` at scale 2** (668 failures). **Fixed: chat-geometry stores its rows from a window every
  screen here holds at scale 2, and says which rows moved.** Classified: in every theme exactly the rows with a
  picture were 15 px taller (one 8 px), all the rows below them moved with them, nothing else; at scale 2 they now
  measured what scale 1 measures. No commit moved them: a picture's box follows the list's height
  (`media::max_image_height`, 16·√h), and the test asked for a 1280 x 800 window, which no screen here holds at
  scale 2 (1600 device px): the window manager shrinks it to the output it lands on, 720 px tall on the 1440p
  monitor now, about 540 on the 1080p one when the rows were stored. The rows are now made in a 900 x 460 window
  (1880 x 1000 device px at scale 2 with the frame) and stored again with the list's size, which the test checks
  first; a failure says, per fixture and theme, which rows' heights changed and by how much, how many rows only
  moved with them, and anything else. `chat-geometry` 2 of 2 after storing them again (the window 940 x 500 and the list 920 x 376 at both scales).
- **L-10, `idle-x11` failing about one run in two** ("re-enabled: threads [] (was <tid>)"). **Fixed: idle-x11
  waits for the alarm thread's name; the product starts it every time.** The test read too early. The source's
  thread is made with `std::thread::Builder::name`, which Rust applies from inside the new thread as it starts,
  so for a moment after `spawn` returned `/proc/self/task/*/comm` still shows the creator's name, and the test
  read that list once, right after auto-away was switched on again. The product had started it: the re-enabled
  source is on the SYNC path, which is `Io::Watching` holding the spawned thread (a failed spawn leaves it
  Unsupported), and it pushes resumes. The test checks that first, then waits up to 1 s for the named thread.
  20 of 20 on the private display.
- **L-11, `media-keys` in full runs** ("timed out after 1 s waiting for the controls up in fullscreen, the
  pointer still"). **Fixed: media-keys checks the fullscreen controls against the platform's pointer; it runs
  on the private display.** Reproduced 3 of 3 on the private display: after F the player's hover was false and
  the window's pointer at (0, 0). At the fullscreen switch GPUI's `Window::bounds_changed` takes the pointer's
  position from the platform, replacing the synthetic one the test had moved onto the video: on the private
  display there is none, on the desktop (where the full runs ran it) it is the owner's, wherever it rested. The
  controls follow it, which is right. The test reads the hover after the switch: on the video the controls must
  come up, off it they must be down. "F right after a move onto the video keeps them up" needs a real pointer:
  HANDOFF §6 c2. 20 of 20 on the private display; out of `REAL_DISPLAY`.
- **L-12, `video-vaapi` one run in three** (stale barcodes; the last frame unlike software decode's). **The VA
  driver's, not ours: on NVIDIA the test reports these two failures INCONCLUSIVE and says why; the evidence in
  HANDOFF §4 ("VA-API on NVIDIA's shim").** Our path maps with `vaSyncSurface`, copies in one fence-waited
  submission and only then releases the surface to FFmpeg's pool; the pictures read were what the same pool
  surface held a few frames before. A 5 ms wait between the map and the copy: 0 of 10 failed (3 of 10 without).
  Each plane's DMA-BUF write fence: never one pending, and 2 of 10 still failed. So the NVDEC shim
  (`libva-nvidia-driver` 0.0.18) writes the exported picture after `vaSyncSurface` returned, with nothing to wait
  on. On AMD and Intel, and for any other failure on NVIDIA, the test still fails. 5 runs on the final build:
  3 passed, 2 inconclusive.
- **L-13, PARITY 5.7.** **Done: a unit test that `perm::*` is the wire's `Permission` enum, by name, both ways**
  (`the_permission_bits_are_the_wires`): the 24 constants read from the model's source against the prost enum's
  `PERM_<NAME>`, and every bit of the enum against the constants. Passes; with `SPEAK` moved one bit it fails.
- **L-14, PARITY 7.14.** **Done: `voice-fullscreen-bubble`.** perf4 streams in a throwaway channel denying Speak
  to @everyone; we watch in fullscreen, muted, a tone into the null-sink microphone. As written then: without
  Speak the bar's bubble shows (C-35 as it stood; the user panel's doesn't; the owner's question a4, and the test
  fails if it changes); with Speak back it is drawn over the bar's mute button, a click on it unmutes with exactly
  one change and it goes. That version: 5 of 5 on the private display. **Changed by decision a4** (`928b754d`,
  2026-12-05): step 1 now asserts that neither `fs-muted-speaking-shown` nor `user-panel-muted-speaking` shows
  without Speak; steps 2 and 3 as before. The changed test: 3 of 3 in the review's verification of 2026-12-05
  (`decisions-2026-12-05/review/verify-rust.md`).
