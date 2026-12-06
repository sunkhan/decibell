# Independent review of the F1 to F13 fixes, `6e4c2dd8..60b03f74` (`wip/land`)

Read-only. Every file was read at `60b03f74` with `git show` / `git diff`, together with the surrounding code
(central's handlers in `src/server/main.cpp`, the community's `central_sync` path, GPUI's `Window::refresh`).
Nothing was built or run. Line numbers are at `60b03f74`.

Severity: **blocker** = wrong behaviour a user or peer would meet, a standing rule broken, a test weakened, or a
document claiming something untrue; **should fix**; **minor**.

## Summary

| Area | Verdict |
|---|---|
| 1. a6 / F1, `voice_engine_state` | Correct. Ordering holds on every path. No change to what is heard. |
| 2. a11 / F2, F3, F7, minors | Correct for a single sender sending in order. A clean session is unchanged. No per-packet cost added. Minors only. |
| 3. a19 / F6 | **One blocker.** `registered_again` can make two devices take turns re-adding and leaving while central is slow. |
| 4. a24 (9) / F5 | Code correct. **One blocker in the docs**: the owner's sleep check expects a 30 s retry that the code doesn't do. |
| 5. Smaller items (F4, a1, probes, toast coverage) | Correct. One unconfirmed way the coverage method could under-count. |
| 6. Branches combined | Consistent: 93 events, golden file, helpers, sign-out clean-up. Doc minors. CLAUDE.md's F11 sentence is still to fix. |

---

## 1. a6 / F1: Studio senders kept per voice engine (`bfdf397d`, `ec9f2327`)

**Verdict: correct.**

**Ordering.** `run_event_bridge` (`crates/decibell-core/src/media/mod.rs:217-267`) emits `running: true` before
it reads its channel and `running: false` after the channel closes. Every `VoiceEvent` of an engine goes through
that one thread, so for one engine the order start, reports, end is guaranteed. Path by path:

- **Join or switch** (`api/voice.rs:196-262`): the old engine is stopped in the background before the new one is
  built. The new engine gets a higher id. The old engine's late reports and its end compare lower and are ignored
  (`StudioSenders::engine_state` / `report`, `session.rs:197-230`). Start events of two engines can arrive in
  either order (two blocking-pool threads); an older engine's start is ignored too.
- **Moderator's move**: no new engine, so no event, and the set is kept. That is the fix.
- **Call**: the model's `leave_community_voice_if_any` / `end_call_async` call `disconnect` (and so
  `studio.leave()`) before the next engine exists. A report from the call engine that arrives before
  `call_connected` is now kept: `enter_call` no longer clears the set.
- **Reconnect**: the core starts a new engine, with a new id.
- **Sign-out**: `disconnect` runs `leave()`, then `reset` keeps the engine id through `left()`.
- **Engine that fails to start**: the bridge is spawned only on `Ok`, so nothing is emitted.
- **Bridge aborted before it ran** (`stop()` → `abort()` on a blocking task not yet started): nothing is emitted
  for that engine, start and end included. Harmless.
- **The model's `disconnect` racing a new engine's start**: on every caller (`leave_voice_channel`,
  `voice_force_notify`, the join error path, the call paths), `disconnect` runs before the next engine is started.

**Id source.** One process-wide `AtomicU64`, starting at 1, `fetch_add`: unique and increasing within the
process. The model starts at 0.

**A consumer that ignores the event** sees one extra field, `engine`, on `voice_user_studio_mode`. Electron
doesn't listen; it is in `NOT_LISTENED`.

**Audio path.** `pipeline.rs` changes only:
- the literal `true` becomes `SPATIAL_IGNORE_STUDIO_DEFAULT`, whose value is `true`, pinned by a test;
- doc comments.

`api/voice.rs` and the receive / mix code are untouched. No sample can change.

**Edited existing test.** The old model test asserted that the set is cleared on a switch, on `enter_call` and on
disconnect. F1 intends to remove the first two, so replacing the test is justified. I traced the new tests: with
the old clearing restored, the move, switch and call ones fail. `the_studio_setting_switch_ends_as_if_the_path_had_started_that_way`
is made stricter (it now also needs the other setting's listener to differ).

No findings.

## 2. a11: the stream fixes (`e6175ea2`, `0446f81d`, `f8577f50`, `15d8cb63`, `7cb58240`)

**Verdict: correct.**

**Tail-hole NACK** (`video_receiver.rs:704-712`, `1123-1132`). A hole is NACKed on the first pass after any
fragment of a frame 1 to 64 ids later is held or in reassembly. Against each case:

- **Reordering across a frame boundary**: a pass that falls between the later frame's first fragment and the
  late tail sends one spurious NACK, answered by one resend (minor m3). In-order delivery is unchanged.
- **Duplicates**: no effect.
- **Keyframe meanwhile**: a complete keyframe resets the cursor, and `prune_obsolete_assemblies` drops the frame
  with the hole, so it is never NACKed. A keyframe still in progress makes the hole NACKable. Correct: the
  sender finished the earlier frame first.
- **5 fps**: the next frame is 200 ms away, so `TAIL_QUIET` (65 ms, more than `MAX_PACE_GAP` + 15) decides. That
  margin is held by a compile-time assert and a test.
- **30 / 60 / 120 fps**: the tests cover every phase of the 25 ms passes. I traced `expire_pending`: the held
  successor gets `NACK_HOLD` on the first pass, because `predecessor_has_live_nack` passes `tail_sent = true`.
- **Viewer joining mid-stream**: deltas are skipped until a keyframe. A partial keyframe's head was already
  NACKed under the old rule, so nothing changes there.

The "one sender sends in order" premise holds: one encoder thread calls `send_frame`, pacing is synchronous, and
parity goes out inside `send_wire` before the next frame starts.

**M2-1** (`all` instead of `any`, gap at most 32): right. A frame lost whole can't be repaired by resends.

**Constants in a clean session.** `RESEND_DEDUPE` (20 → 40 ms) and `TAIL_QUIET` (40 → 65 ms) take effect only
when something is missing, so a clean session is unchanged; `a_clean_session_delivers_on_arrival_and_asks_for_nothing`
covers paced 60-fragment frames. A viewer's own retry comes at about 75 ms, more than 40, so it still passes the
dedupe.

**Retarget (F3).** `retarget` (`video_pipeline.rs:536-540`) stores the route and bumps the epoch under the
history lock. `send` reads the epoch under that lock before `route.load()` (`:634`). Every interleaving either
keeps a frame for the route it was sealed for, or keeps nothing. The only loss is minor m2.

**`PictureKbps` (F7).** Its field is private and its one non-test constructor is `of_total`. All encoder openings
go through `cfg.bitrate_kbps.get()`, and both starts make it with `of_total(total_kbps)` (`media/mod.rs:1168`,
`1440`). That covers:
- `EncoderThread::start`;
- the Windows software fallthrough (`encoder_thread.rs:411`);
- the Linux thread's `EncoderConfig`.

No path changes the native encoder's bitrate mid-stream: `set_total_bitrate` only sizes the history and the resend
budget, which rightly use the total.

**Hot path.**
- Sender: one uncontended lock per frame (the epoch read). The test hook `before_history::run` is `cfg(test)`.
- Receiver: `later_frame_seen` runs once per frame in progress per 25 ms pass.
- `clock::now()` is still `Instant::now()` in the product build.
- Nothing is added per packet.

**Edited existing tests**
- `lost_pli_or_broken_recovery_idr_keeps_re_requesting_keyframe`: frame 1 is now lost whole. **Justified.** The
  test is about re-arming the keyframe request after a gap no resend can close. A partly received predecessor is
  now NACKed and held on purpose; giving up on it is covered by `a_tail_that_never_comes_ends_in_one_keyframe_request`.
- `a_packet_is_resent_at_most_twice_and_not_twice_in_20_ms` → `…_in_the_dedupe_window`: the timings are now
  relative to the constant. **Not weakened.** The value is pinned by `several_viewers_nacks_for_one_loss_take_one_resend`
  (35 ms refused, 70 ms served).
- `native_start_config_uses_picture_bitrate`, removed: it compared a function with its own body, so it could not
  fail. **Justified.** The type now makes "hand the encoder the total" fail to compile. Windows is held only by
  `tools/win-check.sh` / CI.

**Minors**
- **m1** `video_pipeline.rs:544`: `resend`'s doc still says "dedupe spacing (20 ms)"; it is 40.
- **m2** `video_pipeline.rs:634`. If a retarget lands between the epoch read and `route.load()`, the frame is
  sealed for the new route but not kept. A viewer in the new channel that loses a fragment of it can't have it
  resent and asks for a keyframe. One frame per move; an acceptable trade, but no comment says so.
- **m3** `video_receiver.rs:1131`. With reordering, a pass that falls inside the reorder window NACKs a fragment
  that is still in flight. That costs one resend, which the relay forwards to every watcher. Before, the 40 ms
  quiet time meant none. A clean in-order session is unaffected.

## 3. a19 / F6 (`38c7d0b4`, `90c5c728`)

**Verdict: one blocker (B1).** The rest is correct.

### B1 (blocker): `registered_again` follows an automatic re-add that another device is about to undo

Code: `crates/decibell-core/src/net/central.rs:1127-1132`, called at `:839`; `join_added_membership` `:1138-1160`.

`MEMBERSHIP_ADDED` is sent whenever central registers a membership the account didn't have
(`MEMBERSHIP_REGISTER_REQ`, sent by the community on every successful sign-in). That includes a sign-in the core
opened on its own (`rejoin_membership_in` after an earlier push, or a connect loop), which the 10 s quiet leave
exists to undo. F6 now takes any `ADDED` after central's own `REMOVED` as a new registration, deletes the
`left_communities` entry, and connects 3 s later.

The case: the account is on devices A and B, C is a public community, and each community → central exchange takes
L seconds with 3 < L < 13. That is the "central is slow, up to 5 s an exchange" case F6 was about.

1. The user joins C on A, then leaves within a few seconds. Central pushes `ADDED#1` and, about L later, `REMOVED#1`.
2. B gets `ADDED#1`, waits 3 s and connects, because `REMOVED#1` hasn't come yet. C adds the account again
   (`REGISTER(B)`). This step is the same before F6.
3. `REMOVED#1` reaches A (entry marked `told_by_central`) and B. B's session is core-opened, under 10 s old and
   public, so B quietly leaves (`REVOKE(B)`).
4. Central pushes `ADDED#2` for `REGISTER(B)`, then `REMOVED#2` for `REVOKE(B)` about L later. On A, `ADDED#2`
   finds the told-by-central entry, deletes it, and A connects 3 s later. Because L > 3, `REMOVED#2` arrives
   after that. A is the device the user left from: its tile comes back, and A re-adds the account (`REGISTER(A2)`).
5. `REMOVED#2` reaches A while A's session is L − 3 < 10 s old, so A quietly leaves. Central pushes `ADDED#3`,
   then `REMOVED#3`. On B, `ADDED#3` comes after `REMOVED#2`, so B's entry is told-by-central too: B connects
   3 s later. Steps 4 and 5 repeat.

The devices take turns re-adding and leaving for as long as central stays slow, roughly every 2L. Each time:
- the community lists the account joining and leaving;
- both devices' tiles flicker;
- the user's leave doesn't hold.

If one push of the chain takes more than about 13 s, the session that re-added is past the 10 s grace and is
spared, and the leave is undone for good. Before F6, A ignored `ADDED#2` (60 s guard), so this ended after B's one
bounce.

The documents don't list this case:
- the doc comment of `registered_again` (`central.rs:1116-1126`) presents an `ADDED` after `REMOVED` as proof of a
  new registration;
- FEATURES row 4.8 (`docs/FEATURES.md:76`) and HANDOFF §5 (`gpui-client/HANDOFF.md:1730-1743`) list three
  uncovered cases, not this one;
- HANDOFF says the fallback is "never worse" (`:1725`).

**Possible fix**, client only: after a told-by-central `ADDED`, don't connect at 3 s. Wait until the re-add it
may stem from is past the 10 s grace plus a margin (that is, past `REMOVED_REJOIN_GRACE` from the push), and give
up if a `REMOVED` for that address arrives meanwhile. A user's real re-join then reaches the other devices about
10 s later instead of 3. Otherwise, at least name the case in FEATURES 4.8 and HANDOFF §5, and drop "never worse".

### What was checked and holds

- **Spawned quiet leave** (`central.rs:1252-1262`). The session is being left, so anything sent on it later is
  harmless. The task holds the old connection's sender only: after sign-out its send fails, or reaches the old
  account's connection. It never reaches another account's.
- **`left_communities` cleared**:
  - in `sign_out_locally` (`api/auth.rs:471-472`), which both `logout` and `signed_out_elsewhere` go through;
  - on an account switch in central's login (`central.rs:431`).

  `joining_communities` is cleared in `sign_out_locally`. It isn't cleared on the account-switch path, but each
  entry lasts only for its connect.
- **Second push** (`community.rs:534-539`): the `removed_elsewhere.swap` gives `Answering`, so no second leave.
- **Private community**: `Spared` whatever the session's age. After a flagged sign-in is accepted, the answer
  handler (`community.rs:893-905`) clears the flag and the entry. `public` is read only from an accepted answer,
  and `Some(age)` implies one was accepted.
- **`joining_communities`**: set and removed on both outcomes of `connect_with_invite_in`
  (`api/servers.rs:578-598`), with no early return in between.

### Minor

- **m4** `central.rs:1116-1126` and `HANDOFF.md:1722-1725`. Central receives REGISTER and REVOKE as separate
  one-shot TLS connections and runs them on its database pool (`runs_on_strand` is false for both;
  `main.cpp:526-544`). If REGISTER commits first but its thread posts `deliver_to_user` after REVOKE's, a
  join-then-leave reaches devices as `REMOVED`, `ADDED`. F6 then connects on that `ADDED`, an echo, so the result
  is worse than before, not "never worse". The window is microseconds.

  The same entry of the review log states, two bullets apart:
  - "the pre-existing ordering hazard between separate one-shot community TLS connections for register vs revoke
    is unchanged" (`docs/reviews/2026-08-23-community-server-review.md:5142-5144`);
  - "Fixes after the review": a fix that now relies on that ordering.

## 4. a24 (9) / F5 (`724238a9`, `72d16acc`)

**Verdict: code correct; the owner's check documents are wrong (B2).**

### B2 (blocker, documents): the owner's sleep check expects a 30 s retry the code doesn't do

`gpui-client/HANDOFF.md:2229-2231` (c15) and `gpui-client/docs/windows-owner-checks.md:230` (§8) both say: with
the network off for the first minute after waking, the log reads "`[update] the check failed; the next automatic
one in 30 s`" and one more check follows ("'Couldn't check' is not left for 6 hours").

The code (`decibell-release/src/update.rs:120-143`):
1. The wake comes while no check runs. `woke()` arms 30 s and doesn't set `woke_during_check`.
2. 30 s later the check starts. `check_started()` resets the flag.
3. The check fails. `check_ended(failed = true)` finds no wake during it and returns the interval.

The log reads "… in 21600 s", so the owner's check as written fails on correct code. The situation it describes
(Wi-Fi not back 30 s after a wake) still leaves "Couldn't check" for 6 hours. Correct are PACKAGING "When" and
FEATURES (both say only "a wake during a check").

Either correct the two documents, or widen the rule: an automatic check that started within about a minute of a
wake and failed is tried once more after the wake delay. A test for the widened rule would sit next to
`a_failed_check_the_machine_woke_during_is_tried_again_after_the_wake_delay`.

### What was checked and holds

- **No new timer, thread or wakeup.** One `Task` timer, replaced on each arm; GPUI's existing wake notice.
- **Late-timer rule against clock changes.**
  - A wall-clock step forward of more than 10 s delays one check by 30 s; the re-armed 30 s timer then fires on
    time and checks.
  - A step back is never "late". DST doesn't touch `SystemTime`.
  - A busy UI thread more than 10 s late costs 30 s once.
  - It can't keep checks from ever running, and can't make them fire repeatedly, unless the clock is stepped
    forward again every 30 s.
- **`woke_during_check`** is reset in `check_started` and consumed in `check_ended`. `check_ended` runs whenever
  the updater drops the status sender, a panicking check thread included.
- **`shown()`** (rule 6 and no "Checking…" over a shown result): the unit tests match the code.

## 5. The smaller ones

**F4** (`7c237204`): correct.
- The shrink runs after `read_to_end_capped` / `read_body` has finished, so never on a buffer still being written.
- Each fetch shrinks once: the pictures' fetcher no longer shrinks after `fetch_all`.
- With a Content-Length or a sealed file's size known, the buffer is exact and the shrink does nothing. Otherwise
  it is one `realloc`.
- No path now copies a file twice.

**a1, new-sign-in notice** (`2df7bd5d`): correct. `LoginSucceeded` is emitted by central's router before it routes
any later packet of the same connection, so `is_authenticated` is already true for a `DEVICES_CHANGED` that
follows a sign-in. A resume keeps `is_authenticated`, and only `LoggedOut` clears it. A legitimate notice is not
dropped.

**`user_panel.rs` probe**: absent from a `ship` build.
- `decibell_shell::probes` is `decibell_harness::probes`.
- `decibell-app`'s `ship` enables `decibell-harness/ship`.
- `enabled()` is then constant false, and `probe()` returns `None`.

**`probes.rs` / `toast_coverage.rs`**:
- The container markers are each container's first child (`decibell-ui/src/modal.rs:337`,
  `decibell-ui/src/settings.rs:299`, `decibell-voice/src/go_live.rs:650`), so the container's own content is
  laid out after its marker.
- The Go Live options panel is a later sibling of the card, so it is counted.
- `forget_all` and `clear_census` run before the measured refresh, and `Window::refresh` sets `refreshing`, which
  bypasses view caches for that frame.
- Pages behind a modal are no longer counted. The old table's "rename-modal 800 × 600: [account-password]" was the
  page behind it.

**Unconfirmed (U1)**: `toast_coverage.rs:158` takes the container's newest tick, and `:172` drops entries at or
below it. If `run_until_parked` draws a second, non-refresh frame after `clear_census`, a container in an uncached
view gets a newer tick. Content inside a cached child view keeps its first-frame tick and would be dropped. That
is an under-count. Whether a second frame is drawn wasn't established; the commit says two runs gave the same
table. To confirm: count the frames drawn between `clear_census` and the read (or assert one), or compare the
dialog counts with the old rectangle-only method.

**F10 helpers**: `tones::Recorder` uses the same `parec` format. The latency changes from 40 ms to 20 ms, which
doesn't matter here. The tests look right.

## 6. The branches together

- **Event count**: 93 in the model test, `docs/model.md` and the golden file (two entries plus one field;
  `NOT_LISTENED`). No other branch added an event.
- **Exhaustive matches**: the model's `route` and `users::directory` handle `VoiceEngineState`. No other
  exhaustive `CoreEvent` match exists. Every struct literal of the changed payloads has the new field.
- **Helpers changed on one branch**: no stale users of the old forms of `AppVersion` (tuple to struct), `census`
  (kept, plus `census_ordered`), `encoder_config_kbps` (removed) or `set_studio_peer`. The `user-panel` probe that
  T-9's sidebar helper reads is the one `user_panel.rs` records.
- **Sign-out clean-up**: the core (a19, `sign_out_locally`) and the model (F1 `reset` keeping the engine id; a1's
  `is_authenticated` gate) are independent and compatible.
- **Review log**:
  - a19's entry reads in order after the merge: Not covered, Verification, Fixes. See m4 for the conflict inside
    it.
  - **m6** `docs/reviews/2026-08-23-community-server-review.md:5208`: a1's entry says "Left on its own branch
    (F9): the coverage measurement … and the 'same frame' check". In the landed history that is `c2da52dc`, so
    the sentence reads as still pending.
- **FEATURES**: six branches edited different rows. I checked each text against the code:
  - 4.3, 4.8 (but see B1);
  - 7.6, 7.13;
  - 8.1 (the numbers match HANDOFF §4's table);
  - Auto-update.
- **HANDOFF**: c15 is wrong (B2). **m5** `HANDOFF.md:1947` still says "(92 routed events)".
- **Should fix (F11, not in the stack)**: `CLAUDE.md:374-375` still says `MEMBERSHIP_REMOVED` goes "to every
  device of the account". F11 named it. HANDOFF step 0 plans it at landing ("correct `CLAUDE.md`'s
  `MEMBERSHIP_REMOVED` sentence"); none of the 27 commits makes it.
- **m7**: the a11 and a6 core changes (NACK rules, dedupe, retarget, `PictureKbps`, the new core event) have no
  entry in the review log. CLAUDE.md asks for one per shipped fix. The 2026-12-05 a6 / a11 builds had none either.

## Not done

Nothing was compiled or run, so whether the stack builds and passes together is not confirmed here. The likely
compile risks I read for came out clean:
- the borrow in `check_missing`, a shared borrow beside disjoint field borrows;
- the imports in `media/mod.rs`;
- `video_send_tests` reaching `PictureKbps` and `history_capacity` through `use super::*`.

The Windows paths were not read beyond the `PictureKbps` plumbing.
