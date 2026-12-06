# Review of the 23 commits that built the decisions (2026-12-05)

The owner built all 21 changes of this folder himself, with another tool, in 23 commits `41e640aa..8b96259a`
(one per decision, the id in the subject; two follow-ups). This page is the review he asked for: what each
decision's code does against its note, what was run, and what is left to fix. The full reports are in
`review/` (one per group of changes; each has the note's rules one by one, the open points and the choice taken,
the tests read, the documents, and the small points this page only counts).

**How it was reviewed.** Six reviewers read the code at `8b96259a` against the notes and the owner's words,
read-only and independently (`review/sound.md` a9 a10 a6; `voice-ui.md` a2 a3 a4 a5 a7 T-9; `streams.md` a11;
`toasts-pictures.md` a1 a15; `small.md` T-6 T-10 T-11 T-12 T-14 a12 a24 (9); `a19.md`). Two runs verified it in
a separate checkout (`review/verify-rust.md`, `review/verify-servers.md`). Nothing here was judged by ear or by
eye: the listening tests and the checks on the desktop stay the owner's (`gpui-client/HANDOFF.md` §6 (b) to (e)).

## What was run on `8b96259a`

| Check | Result |
|---|---|
| The four `cargo check` configurations, `cargo clippy … -D warnings`, `tools/win-check.sh` | pass |
| `cargo test --locked --workspace --no-fail-fast` | 1,006 passed, 0 failed, 68 ignored (976 / 68 before) |
| The core's `cargo test --locked --lib` | 633 passed, 0 failed, 14 ignored |
| Tests added / removed by the 23 commits | 53 added, none removed, none newly ignored |
| Windows Native Check (GitHub) on `8b96259a` | green |
| Central: e2e suite, plain and under ThreadSanitizer | 427 passed, 0 failed; no report |
| Central under AddressSanitizer + UBSan | no sanitizer report; one check fails in 4 of 5 runs, and in 5 of 5 on the commit before a19 (a race in the test, below) |
| Central's schema | unchanged by a19 (no migration check needed) |
| Community server: build with the new `.proto`, e2e suite | 780 passed, 0 failed |
| Every self-test once, private display (320 of 327; the 7 that need the real desktop left out) | 310 passed, 9 failed, 1 inconclusive (below) |
| The 20 self-tests these commits added or changed, three runs each | 20 of 20 passed 3 of 3 |

The ten self-tests that did not pass:
- **Broken by T-9, 3 of 3: `voice-switch`, `voice-golive-software`.** In a voice session the user panel is now
  about 40 px taller, so the sidebar row these tests click lies below the list's visible end (with the test
  profile's crash-report banner on top); they click without scrolling and nothing starts. The switch itself is
  not at fault. Repaired on the session's side (F10).
- **This machine, not the commits: `voice-stream-audio`, `voice-stream-sound`, `voice-central-resume`,
  `voice-stream-menu`, `voice-fullscreen-bar`, `call-stream-menu`** ("parec read only 3840 samples"). The owner's
  running game held about 1,340 pipes, which puts the user over the kernel's soft pipe allowance, so new pipes
  get 8 KiB instead of 64 KiB and the tests' recording helper stalls. Reproduced outside the client. The helper
  is being made independent of the pipe's size (F10).
- `voice-echo-room`: failed once (5 of 6 plays at two of its rigs), passed twice. a10 is in its path; one miss
  does not show a cause. Being run more.
- `video-vaapi`: inconclusive 3 of 3, the known VA-API shim case on NVIDIA.

## Result per decision

| Id | Commit | Verdict | Left to fix |
|---|---|---|---|
| a1 | `18c0a77a` | built as decided in code | F9 (the coverage measurement; a test's claim) |
| a2 | `6b5ef8f3` | built as decided | none (small points in the report) |
| a3 | `c87ad25f` | built as decided | none |
| a4 | `928b754d` | built as decided | none |
| a5 | `8b1d5abf` | built as decided | none |
| a6 | `2c1b5576` | built, one defect | **F1** |
| a7 | `4e2d7c35` | built as decided (the gate is untouched) | none |
| a9 | `b68aef79`, `ea86a7a2` | built as decided | none |
| a10 | `226867e6` | built as decided | F13 (one sentence in FEATURES) |
| a11 (1) | `640b489d` | built as decided | F7, F8, F12 |
| a11 (2) | `a45d453f` | built, two gaps | **F2**, **F3**, F8 |
| a12 | `3860579f` | built as decided | none |
| a15 | `0a12756b` | built, one defect | **F4** |
| a19 | `9e86190c`, `8b96259a` | built as decided; the wire and server change is exactly the push | **F6**, F11 |
| T-6 | `5891046d` | built as decided | none |
| T-9 | `882855db` | built as decided | F10 (two self-tests it broke) |
| T-10 | `61d4f76e` | built as decided | none |
| T-11 | `4098552f` | built as decided | none |
| T-12 | `b9e26688` | built (lilac `#bdbcfd`) | none in code; the owner asked to see it first, and built it himself |
| T-14 | `f9f13d90` | built as decided (the OLED badge went too) | none |
| a24 (9) | `f5ef36eb` | built as decided | **F5** |

No reviewer found a blocker in code. No existing test was weakened or deleted; the tests whose expected numbers
changed (a9's steady tone, a6's Studio reference, one NACK timing test) changed because the decision changed the
behaviour, each one stricter or equal.

## Fixed on 2026-12-06

The owner read this page and said of the items below: "You fix it." Each was fixed on its own branch by the
reviewer who had found it, with tests that fail without the fix; the branches were stacked (39 commits on
`6e4c2dd8`) and then read as a whole by a reviewer who had seen none of it (`review/fixes-second-review.md`).
That second reading found two faults in the fixes themselves, both corrected before landing; the final
verification of the whole stack is `review/verify-final.md`.

| Item | Outcome | Commits |
|---|---|---|
| **F1** a6 | Fixed: who sends in Studio Mode is kept per voice engine (each engine numbered, its start and end announced by a new core event, `voice_engine_state`), so a moderator's move keeps it; a late event from the engine just left changes nothing; a call's peer reported before the call shows connected is kept. Events and bookkeeping only: no sample changes, the sample-exact tests pass unchanged. | `bfdf397d`, `ec9f2327` |
| **F2** a11 | Fixed: a viewer NACKs a frame's tail as soon as a later frame proves it was sent; tests at 120, 60 and 30 fps at every phase of the 25 ms pass. A clean session is unchanged. | `f8577f50`, `7cb58240` |
| **F3** a11 | Fixed: the history's epoch is read before the route, and a frame sealed before a retarget is refused. | `0446f81d` |
| **F4** a15 | Fixed: picture files are handed over at their exact size (remote pictures and attachments), so the caches hold what they count. No cost for an attachment; one `realloc` without a copy for a remote picture. | `7c237204` |
| **F5** a24 (9) | Fixed: a wake during a check is remembered; a timer that fires more than 10 s past its wall-clock deadline waits 30 s; a check near a wake that fails is retried once, 30 s later (the second reading's B2: the first fix retried only for a wake that came during a check). Still one timer, no new thread or wakeup. Rules 5 and 6 tested. | `724238a9`, `dd76f0d5`, `25c45264` |
| **F6** a19 | Fixed: tests run the quiet-leave path, a refusal while flagged and both emissions; a second push sends no second leave; a push during the user's own join is left alone; the removals a device remembers are cleared at sign-out and account switch; the leave is sent from a task (it could hold every later packet from central for 5 s). **The quiet leave now happens only in a public community** (a private one never adds on sign-in). The race stays open in one form (below). An attempt to follow a re-join at once was taken out again (the second reading's B1: under a slow central two devices would take turns re-adding and leaving). | `38c7d0b4`, `06f5149f` |
| F7 a11 | Fixed by type: the encoder's target is `PictureKbps`, which only the chosen total can make; a start that hands over the total no longer compiles, on Linux or in the Windows type-check. | `e6175ea2` |
| F8 a11 | Measured and recorded in `HANDOFF.md` §4: 2 % loss at 60 fps, 15 NACKs, 15 fragments filled, 0 keyframe requests (18 before a11), 59 to 60 pictures a second; picture plus parity 2 to 7 % over the chosen number on noise. Not reproduced: the low-bitrate corner (NVENC stayed under its target), 10 000 kbps at 120 fps (the test source stalled), and loss at 120 fps (the test streams are 60 fps). | `fb3d955b` |
| F9 a1 | Done: the coverage measured again (`docs/toast-coverage.md`: 57 of 172 placements over a control, never a control of the kit's own dialogs; on the earlier 39 screens 52 of 156 against 53); the harness's stale area and a second fault in its method (it counted controls under a modal) fixed; `shell-toast-place` checks the same-frame move for the member list and the friends rail. | `c2da52dc` |
| F10 | Done: the voice self-tests bring a sidebar row into view before clicking it; the recording helpers read while `parec` runs (an 8 KiB pipe no longer stalls them). | `b674d356`, `d3e4f05e` |
| F11 a19 | Done: FEATURES 4.3 / 4.8, `HANDOFF.md` §5 and the review log say which devices the push reaches and what is not covered; `CLAUDE.md` corrected. | `90c5c728`, `be94256a` |
| F12 a11 | Done: FEATURES 8.1 says "about", with the measured overshoot. | `60b03f74` |
| F13 a10 | Done: FEATURES 7.6 says "where the device offers it"; `voice-devices` now checks every stream it opens at 48 000 Hz. | `9340cc38`, `0487ab67` |

Also fixed while there, from the reports' small points: a "New sign-in" notice arriving just after a sign-out
could show the previous account's device and address to the next account (`2df7bd5d`); a timer that woke every
3 seconds for a hidden speaker while every person tile was pinned (`aca79d3f`); a count formatted by hand in the
"+N more" list; the sign-in page's version line formatted on every render; several tests that could not fail
were made able to; the documents and captures the notes asked for.

**Two numbers of a11 (part 2) changed in the fixes**, for the owner to confirm: the sender's resend dedupe is
40 ms (was 20: several viewers' NACKs for one loss take one resend), and a frame's tail counts as quiet after
65 ms (was 40: the unsent second burst of a slow 5 fps frame is not NACKed).

**Left for the owner from the fixes** (none blocks; each is in `HANDOFF.md` §6):
- a19: confirm that the quiet leave only in public communities stands. One race stays open and cannot be closed
  in the client: central seconds behind the community, a leave and a re-join inside that delay, and another
  device's own connect accepted in the 10 s before the late push: that device then leaves the membership the
  person just made again (in a public community, repaired by joining again). Closing it needs the community's
  sign-in answer to say whether it added the account, a wire change beyond the one he allowed. A re-join within a
  minute of a leave shows on the account's other devices at their next sign-in.
- a2: when pinned people overflow the person tiles, do the streamers already shown keep their tiles (as built,
  the note's recipe) or do they take them in roster order (the note's rule 7)?
- a24 (9): the overnight-sleep check (c15; on Windows `docs/windows-owner-checks.md` §8).
- T-12: he had not seen the lilac before it landed; the captures were shown to him on 2026-12-06.

## The final verification (2026-12-06, on `4b74d960`: the owner's commits and all the fixes)

| Check | Result |
|---|---|
| The four `cargo check` configurations, `cargo clippy … -D warnings`, `tools/win-check.sh` | pass |
| `cargo test --locked --workspace --no-fail-fast` | 1,034 passed, 0 failed, 68 ignored |
| The core's `cargo test --locked --lib` | 654 passed, 0 failed, 14 ignored |
| Every self-test once, private display (320 of 327; the 7 that need the real desktop left out) | 319 passed, 1 failed (`chat-live`) |
| `chat-live` again | failed 2 of 11 runs in all ("timed out after 10 s waiting for the next older page"); no commit here touches paging; cause not found |
| The 20 self-tests whose code or helpers changed, three runs each | 20 of 20 passed 3 of 3 |
| `release_e2e.py`, the updater cases, three times | 19 of 19 each |
| `theme_screens`, `toast_coverage` | pass; the coverage table is `docs/toast-coverage.md`'s, and the measurement does not under-count (one full frame per measurement, counted) |
| `voice-echo-room`, 10 runs with a10 and 10 without, interleaved | 8 of 10 either way; at the 60 ms rig a10 removes less echo (median 49.8 dB against 75.8 dB, p about 0.09): a lean, not a proof; the owner's listening test decides |

The full report, with every run of the echo comparison, is `review/verify-final.md`. The servers' suites were
not rerun: nothing under `src/` or `proto/` changed after `8b96259a`.

## To fix (as found on 2026-12-05; kept as the record)

Each item: what is wrong, where, a fix, and the test that should exist afterwards. **Bold** ids are code.

**F1. a6: a moderator's move forgets who is in Studio Mode.** `VoiceSession::enter` clears `studio_peers` on any
channel change (`gpui-client/crates/decibell-model/src/live/voice/session.rs`, called from
`events/voice.rs` on a forced move), but a move does not restart the engine (`rebind_voice_group`,
`crates/decibell-core/src/api/voice.rs`, swaps only the MLS group) and the engine reports a peer's Studio Mode
only when it changes (`set_wire_stereo`, `media/pipeline.rs`). A Studio sender moved along with us is then drawn
on the stage while heard unplaced, with the setting on, until they toggle Studio Mode or leave. Fix: clear the
set only when a new engine starts (a join or a call), or have the engine announce its current Studio senders
again after a move. Test: a model test that a forced move keeps (or regains) a reported Studio sender.

**F2. a11 (2): a hole at the end of a frame is still given up without a NACK at 120 fps.**
`crates/decibell-core/src/media/video_receiver.rs`: a hole in a frame's last parity group (or anywhere in a frame
of five chunks or fewer) is NACKed only after the frame was quiet for 40 ms, and counts as "a NACK is out" only
from then; until then the next frame's hold is the old 25 ms. At 120 fps a maintenance pass between 33 and 40 ms
after the lossy frame's last fragment (about a quarter of the cases) drops the chain and asks for a keyframe with
no NACK sent; at 60 fps the margin is 1.7 ms. At 120 fps and about 6.9 Mbps or less every delta frame is of this
kind. No worse than before a11, but the repair is missing exactly there. Fix (either): treat a predecessor with a
missing fragment that is not yet quiet for 40 ms as waiting, or NACK a frame's tail as soon as a fragment of a
later frame has arrived (that proves the tail was sent). Test: a tail hole with a held successor at 120 fps is
NACKed and repaired, no keyframe request.

**F3. a11 (2): a frame sealed for the old channel can be stored after a stream moved.**
`crates/decibell-core/src/media/video_pipeline.rs`: `send()` loads the route and seals the frame before
`begin_frame` reads the history's epoch. A `retarget` in between (a stream moved to another channel, from another
thread) gives a frame sealed under the old group's keys the new epoch; it is stored, and a NACK naming its frame
id is served on the new socket. The window is one frame's sealing time per move, and what goes out is ciphertext
the new channel cannot open, but it is the trap the note names. Fix: read the epoch where the route is loaded (or
keep the route and compare it at `begin_frame`). Test: a retarget between sealing and `begin_frame` stores
nothing.

**F4. a15: a linked GIF is counted at its length but holds its buffer's capacity.**
`gpui-client/crates/decibell-chat-content/src/pictures/fetch.rs`: the attachment branch shrinks its buffer, the
remote branch does not; `decibell_unfurl::RemoteImages::fetch` returns `Bytes::from(body)` of a `Vec` grown by
`extend_from_slice`, and `bytes` keeps the whole capacity. A 4.1 MiB GIF from a link counts as 4.1 MiB and holds
up to 8; seven of them read as 29 MiB and hold about 56. Fix: `shrink_to_fit` in the remote branch (or in
`RemoteImages::fetch`). Test: the kept buffer's capacity equals its length for a remote source.

**F5. a24 (9): a wake that finds a check running is lost, and two rules have no test.**
`gpui-client/crates/decibell-app/src/updater.rs`: on wake, if a check is already running the handler returns. If
that check began before the network was back it fails, and the next one is 6 hours away (on Linux only when the
timer's deadline lands in the second before the wake signal; on Windows whenever the thread-pool timer counts
time asleep, which is not settled). Fix: remember a wake that arrived during a check and, if that check fails,
arm the next one at the 30-second wake delay. Tests: that case; rule 5 (the timed check is skipped while an
update is downloaded); rule 6 (a timed check that fails keeps the update already found).

**F6. a19: nothing runs the quiet-leave path, and one race is unsettled.** The branch that sends a leave to a
session the core opened less than 10 s before (`Removal::Leave`, `crates/decibell-core/src/net/central.rs`) is
covered only by the pure decision table; a refusal while flagged (`net/community.rs`) and the "no loop" /
"no client" emissions have no test either, yet `PARITY.md` 4.8 was set to `done`. Test: a removal that meets a
live core-opened session under 10 s old sends exactly one leave and drops the tile; a refusal while flagged.
Unsettled: the 10 s grace assumes the community's notice reaches central within moments. It travels through one
serialised queue (`src/community/central_sync.hpp`: one exchange at a time, up to 5 s each when central is slow),
so "leave, then join again" within that lag, with another device online, could end with that device quietly
leaving the membership the person just made again. Read the client paths involved and either rule it out or
close it (for instance by honouring a `MEMBERSHIP_ADDED` that arrives after the `MEMBERSHIP_REMOVED`, which
would also end the 60-second blind spot of F11).

F7. a11 (1): `native_start_config_uses_picture_bitrate` (`crates/decibell-core/src/media/mod.rs`) asserts its own
function's body: it passes if either start goes back to feeding the encoder the total. Replace it with a test
that fails then (the value each start hands the encoder, through a seam).

F8. a11: the measurements the note asked for are not on record. Record in `HANDOFF.md` §4: `voice-watch-lossy`
with NACKs served (NACK datagrams sent, fragments filled, keyframe requests over 20 s, beside the earlier 18), the
pictures a second it measured (PARITY 8.9 replaced "54 to 56 of 60" with the assertion's "> 30"), and the wire
rate at `DECIBELL_GOLIVE_MEASURE=10000` and `=20000`.

F9. a1: the coverage measurement the owner was promised was not made (`gpui-client/docs/toast-coverage.md` is the
old table); its harness would measure a screen without the shell at the previous screen's area
(`crates/decibell-app/tests/toast_coverage.rs`: the recorded area is a thread-local keyed by window id and is
never cleared between screens); and `shell-toast-place` checks "the same frame" only for the banner, not for the
member list and the friends rail (the code does move them in the same frame). **Being done by the reviewing
session** on `wip/review-tests`.

F10. Self-tests: `voice-switch` and `voice-golive-software` must bring the sidebar row into view before clicking
it (T-9 made the panel taller); the recording helper `monitor_level` must read while `parec` runs. **Being done
by the reviewing session** on `wip/review-tests`.

F11. a19, documents: `docs/FEATURES.md` 4.8 says the account's other devices drop the community "connected or
not", which is untrue for a device that misses the push (cut off from central, or signing in while the row is
deleted); FEATURES 4.3 and `CLAUDE.md` say "every device" where the device that asked for its own clean-up is
left out; nothing says that a re-join within 60 seconds of a leave is not followed by the account's other devices
until their next sign-in; the review-log entry lacks its verification (the numbers are in the table above).

F12. a11 (1), documents: `docs/FEATURES.md` 8.1 says the video bitrate "is all the stream sends". The flat 5/6
lands on the chosen number at ordinary settings (about 10.1 Mbps for 10 000 at 60 fps) but above it at low
bitrates and high frame rates (about +27 % for 3 000 at 120 fps, +45 % for 1 000 at 60 fps, by arithmetic): say
"about", and name the exception.

F13. a10, documents: `docs/FEATURES.md` 7.6 says every Linux stream opens at 48 kHz; the code does it where the
device offers it.

## For the owner to know (decided or accepted, not defects)

- **T-9**: in a voice session the user panel is about 40 px taller, so the sidebar shows about one channel row
  fewer.
- **a11 (2)**: when nobody serves a NACK (an older streamer build, the relay picking the account's other device,
  the resend budget used up), the keyframe request now goes out about 140 to 190 ms after the hole is certain
  (it was 25 to 50 ms): a slightly longer freeze in that case, the price of waiting for a resend. A member who
  is not watching can make a streamer spend its whole resend budget (10 % of the bitrate), the bound the note
  accepted. A clean session has no added delay.
- **a10**: a headset that offers only 44.1 kHz behind PipeWire is now resampled once, by PipeWire.
- **a9**: a keepalive frame is 45 to 46 bytes at 64 kbps (92 the first), not "32 or less" as the first commit
  asserted; the follow-up corrected the test and FEATURES.
- **a6**: Reset on the stage resets the people drawn; a hidden Studio sender keeps their stored place.
- **Not from these commits**: central's suite has a race of its own under AddressSanitizer ("a status burst past
  the bucket ends on its last value": the test reads `users.presence_status` right after the delta, before the
  handler's save has committed; `src/server/tests/e2e.py`, 5 of 5 on the commit before a19).

The 56 small points (a test gap, a stale comment, a sentence in a document) are in the reports, per change, under
"Minor".
