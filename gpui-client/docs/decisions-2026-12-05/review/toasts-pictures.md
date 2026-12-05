# Review: a1 (toasts in the middle view, "New sign-in" banner) and a15 (large animations kept encoded)

Reviewer: `toasts-pictures`. Repository `/home/sun/Desktop/decibell`, branch `gpui-client`, head `8b96259a`.
Commits: a1 `18c0a77a`, a15 `0a12756b`. Read-only review: nothing built or run. Paths are from
`gpui-client/` unless they start with `docs/`, `proto/` or `src/`.

---

## a1. Toasts move into the middle view; "New sign-in" becomes a banner (`18c0a77a`)

### (a) Verdict

**Built with differences.** The placement, the banner and the cached-view handling are correct as far as I can
tell from the code. What differs:
1. The owner's last step was not done: `docs/toast-coverage.md` was not measured again or rewritten. It still
   describes the old 158 px placement and the 20 s toast, and FEATURES still points to it as the record of what
   toasts cover. HANDOFF marks a1 "Built" while its own text still says "Then measure … and tell him".
2. PARITY 9.15 says `shell-toast-place` checks that toasts move in the same frame with side columns. It does
   not: it checks that only for the banner.
3. The measurement harness, `toast_coverage.rs`, would give wrong rows for the screens that have no shell, because
   it keeps the toast area from the previous screen (S1).
4. No entry in the review log (the note's Documents asks for one).

### (b) Rules

| # | Rule | Status | Where |
|---|---|---|---|
| 1 | Centred on the middle column, 14 px under its 48 px header; Discover and an empty DM 14 px under their top | met | tags and header heights `crates/decibell-shell/src/main_view.rs:174-180`, pane recorder `:224`; chat column `crates/decibell-shell/src/server_pane.rs:213-220` (header 0: the box starts under the header, and with no channel there is no header, so it is consistent); DM `crates/decibell-home/src/dm/mod.rs:104-123` (48 for a conversation, 0 for the empty state); choice `crates/decibell-ui/src/toast.rs:245-252`; origin `toast.rs:304-313`; called at prepaint `crates/decibell-ui/src/popover.rs:255-259` |
| 2 | Cards keep their widths; the stack is no wider than its widest card; it overflows and is clamped 8 px inside the window | met | the column has no `.w()` / `.px_4()` (`toast.rs:351-360`); clamp `toast.rs:309-312` (`max_left.max(min_left)` handles a stack wider than the window) |
| 3 | No shell: 46 px under the visible top, centred | met | `toast.rs:309` (`TITLEBAR_HEIGHT` + 14); `clear_toast_area` in Booting and SignIn, `crates/decibell-shell/src/shell.rs:68,74` |
| 4 | Layering unchanged; same place with Settings or a dialog open | met | `TOAST_PRIORITY` unchanged (`toast.rs:351-352`); Settings checked by `shell-toast-place` |
| 5 | The toast moves in the same frame when a strip appears or a side column changes | met in code; tested for the banner only | recorders run at prepaint inside the views whose bounds change. The deferred layer is prepainted after the root (`vendor/gpui-src/crates/gpui/src/window.rs:4256-4261`); a cached view replays only when its bounds are unchanged and it isn't dirty (`view.rs:596-617`), and a dirty child marks its ancestors dirty (`window.rs:2674-2686`) |
| 6 | Everything else about a toast unchanged | met | only the stack's placement changed in `toast.rs` |
| 7 | Banner text for one and for n ≥ 2 sign-ins, count through `Regional`, place joined by " · ", one line with "…" | met | `crates/decibell-model/src/live/devices.rs:92-105` (`Regional::get().group`); truncating text in a `flex_1 min_w_0` box, `crates/decibell-ui/src/structure.rs` Notice branch |
| 8 | "Review devices" opens Settings → Devices and dismisses; ✕ with tooltip "Dismiss" | met | `crates/decibell-model/src/actions/devices.rs:14-20`; `structure.rs:470` (LinkButton), `:483` (tooltip) |
| 9 | One banner; the same device id changes nothing; a new id adds 1 and becomes the latest | met | `devices.rs:236-256` |
| 10 | Memory only, cleared at sign-out | met | `Devices::reset` (`devices.rs:264`) from `events/misc.rs:68`; every sign-out goes through `events/auth.rs:72-89` (the only caller of `Auth::logout`) |
| 11 | Order: connection strip, sign-in banner, crash notice, server bar | met | `main_view.rs:233-317` |

**Cached views, case by case.** The pane recorder lives in `MainView`, the column recorders in `ServerPane` and
`DmPane` outside their cached children, and every recorder writes only during prepaint. A replay leaves the
record as it was, which is right because a replay means the same bounds. Text channel → DM, Home, voice or
Discover: `MainView` renders again (its `Shown.view` changes) and records the new tag. The previous view's column
keeps the old tag and is ignored. Coming back: `PaneHost` builds a fresh pane for a changed slot
(`crates/decibell-shell/src/slots.rs:245-266`), and `MainView` drops `server_pane` outside the server view
(`main_view.rs:157-172`), so the new pane renders and records in that same frame. A view that wasn't drawn in
the previous frame can't be replayed (`view.rs:597-600`).

Sign-out → sign-in: `Shell` clears the record when it renders SignIn. The new `MainView` records in its first
frame, before the toast layer's prepaint.

Image viewer: the main tree is still laid out under it, so the toast stays on the middle view, above the viewer.

Window fullscreen (voice): the pane is still recorded, so the toast sits at pane top + 48 + 14 over the video.
That is the open point's recommended choice.

No frame is requested. The toast layer's prepaint does one `HashMap` lookup and allocates nothing. `record()`
allocates only on a window's first entry.

### (c) Open points and the choices taken

All the recommended choices were taken:
- 14 px under the 48 px header.
- 46 px when there is no shell.
- Discover and the empty DM: 14 px under their own top.
- Window fullscreen keeps the voice pane's place.
- "Review devices" dismisses the banner.
- Memory only.
- The banner stays after its device is signed out.
- The crash notice is drawn with `Banner::notice` (its ✕ is now `IconName::Close`; probes `crash-banner` and
  `crash-banner-dismiss` kept).
- The owner's answer is respected: toasts stay above dialogs, and there is no second place for them.

All of these choices are reasonable.

### (d) Findings

**Blocker**
- **B1. The coverage measurement owed to the owner was not done, and the documents say otherwise.**
  `gpui-client/docs/toast-coverage.md` is unchanged since `9709cd7f`. It still reads "`TOAST_TOP_OFFSET` = 158 px"
  (`:3`) and "`kit-toast-input` reads … 158 px down" (`:23`), gives "20 s for "New sign-in"" (`:32`), and its whole
  table is the old placement.
  - `docs/FEATURES.md:177` (Toasts) still points to that page for what toasts cover.
  - `HANDOFF.md:1766-1774` marks a1 **Built** while keeping "Then measure `docs/toast-coverage.md` again and tell
    him what a toast still covers". The note's Documents asked HANDOFF to "say what the new coverage table shows".
  - `PARITY.md:187` (9.15) is `needs owner`. The header defines that as "everything one Linux machine … can test is
    tested and passed", and this measurement can be run here.
  - So 9.15 should be `partial` (Missing: the re-run and the rewrite of `toast-coverage.md`, and the summary given
    to the owner) until it is done. S1 must be fixed before the run.
- **B2. PARITY 9.15 overstates what `shell-toast-place` tests.** `PARITY.md:187` says the test checks that toasts
  "move in the same frame with banners and side columns".
  - Same frame is checked only for the sign-in banner: `crates/decibell-shell/src/selftests.rs:633-660`.
  - For the member-list and friends-rail toggles (`:620-630`, `:696-700`), `assert_toast_placed`
    (`selftests.rs:570-605`) dismisses every toast, pushes a new one after the toggle, and waits 250 ms plus a
    settle. A toast that followed a side column one frame late would pass.
  - The code does satisfy rule 5 (see (b)), so the fix is either the wording or a same-frame check after a toggle.

**Should fix**
- **S1. `toast_coverage.rs` anchors screens without a shell on the previous screen's middle view.**
  - The area is a thread-local keyed by `WindowId` (`crates/decibell-ui/src/toast.rs:237`). The measurement opens
    a new `HeadlessAppContext` for every screen and size on the same test thread
    (`crates/decibell-app/tests/toast_coverage.rs:86-117`).
  - Each new app's first window gets the same slotmap `WindowId`, and nothing clears the map between screens:
    `clear_toast_area` runs only when a `Shell` renders SignIn or Booting.
  - So `kit-dialogs` (`toast_coverage.rs:68`, a `KitDialogs` view with no shell, `crates/decibell-ui/src/kit.rs:1024-1030`)
    is measured at the middle view recorded by `join-dialog-resolved`. For its 1280 × 800 rows that is the
    800 × 600 window's area, where the 46 px fallback was expected. Any other shell-less screen is affected the
    same way.
  - Fix: call `decibell_ui::clear_toast_area` in `open()`, or drop a window's entry when the window closes.
    Entries are never removed today (minor in the app, where window ids are unique).

**Minor**
- m1. No test clicks the banner's ✕ (`sign-in-banner-dismiss`). Dismissal is tested only through the model
  (`shell-toast-place` calls `dismiss_sign_in_notice` directly, and the unit test does the same).
- m2. `shell-toast-place` calls `open_dm(2, "perf2")` (`crates/decibell-shell/src/selftests.rs:692`). On the local
  stack uid 2 is bob: the seed registers alice, bob, … in that order, and the model tests use `open_dm(2, "bob")`.
  Only the label is wrong; placement is unaffected.
- m3. Stale comments in `crates/decibell-voice/src/selftests.rs:716` and `:3291` ("158 px below the window's top").
  The note listed only the settings one, which was fixed.
- m4. No entry in `docs/reviews/2026-08-23-community-server-review.md` (asked for by the note's Documents and by
  CLAUDE.md).
- m5. `PARITY.md:189`'s summary ("50 done, 46 needs owner, 7 partial (2.1, …)") doesn't match the table (58 /
  45 / 0 at head). It was already stale before a1, and a1 and a15 each changed a status without updating it.

### (e) Tests

| Named by the note | Present | What it asserts | Gaps |
|---|---|---|---|
| unit `toast_origin` (centred, 14 px, clamped both sides, 46 px fallback) | yes, `toast.rs:616` `toast_origin_places_and_clamps` | exact points for all four cases | none |
| unit: a column with another tag is ignored; `clear_toast_area` gives None | yes, `toast_area_ignores_mismatched_column_and_clears` | pane only, column used, stale column ignored after a tag change, cleared | none |
| `kit-toast-input` 46 px | changed `crates/decibell-ui/src/kit_tests.rs:1015` | top 46 ± 1, centred | justified edit (158 → 46, `about` updated) |
| `shell-toast-place` | yes, `crates/decibell-shell/src/selftests.rs:607-733` | ±1 px: #general with members on, off and on again; DM with rail on, off, and empty; Home; voice; Discover; banner +36 px in the same frame and back after dismissal; unmoved over Settings | same frame for side columns not checked (B2); the voice step doesn't join a channel; the banner's ✕ isn't clicked |
| model `a_new_device_is_announced_and_sign_out_clears_people` rewritten | yes, `crates/decibell-model/src/live/tests.rs` | no toast; count 1 with exact text; second device: count 2, plural text, latest 6; same id: still 2; `LoggedOut`: None | none |
| unit `note_sign_in` / text (dedupe, plural, empty address) | yes, `crates/decibell-model/src/live/devices.rs` `sign_in_notice_dedupes_counts_and_formats` | exact texts, dedupe, dismissal restarts the count at 1 | none |
| `stack_live` `devices_list_and_sign_out` | changed | `signInNotice` count 1, `latestId` = B, text prefix; no "New sign-in" toast | the negative toast check reads the first `toasts` dump (weak); the positive check is the one that matters |
| `settings-new-sign-in-banner` | yes, rewritten (`crates/decibell-settings/src/selftests/accounts.rs`) | banner text prefix and suffix; no toast; click `sign-in-banner-action`: Settings on Devices, banner gone (model and flag), new device listed | ✕ not exercised |
| `close_new_sign_in_toast` → wait for the banner | yes (`wait_new_sign_in_banner`) | waits for `sign_in_notice` | it no longer calls `close_toasts`; justified, the only toast it closed no longer exists |
| `toast_coverage.rs` re-run, `toast-coverage.md` rewritten | the harness was updated; **not run and not rewritten** | — | B1, S1 |

Every test that waited on the old toast was moved to the banner; none was only deleted. I checked this with a grep
of the parent commit: the model unit test, `stack_live`, the settings self-test and helper. The remaining
"New sign-in" strings are sample text (`kit_tests.rs:1024`, `capture_screens.rs:22`, `toast_coverage.rs:186`), as
the note allows.

### (f) Documents

- FEATURES 1.5 (Device list), Crash reports and Toasts are updated and match the code. Toasts still cites the
  stale `toast-coverage.md` (B1).
- PARITY 1.5, 9.1 and 9.2 renamed correctly. 9.15: overclaim (B2), and its status should be `partial` (B1).
- HANDOFF a1: "Built" with the measurement still owed (B1). c1 updated.
- audit2-a A-2 and audit2-d D-21 updated, and they don't claim the measurement.
- `toast-coverage.md` not rewritten (B1). Review log missing (m4).

### (g) Scope

- The kit's `Banner` changed shape (link, probes, `gap_3`, truncating text). Its only users are the kit gallery and
  the two main-view notices: in scope.
- The crash notice redrawn with `Banner::notice`: the note's recommended open point.
- `toast_coverage.rs` now runs `Model::init` and `init_features` for **every** screen, not only the four main
  views the note named. That matches `theme_screens.rs`, but it is not how the 2026-12-04 table opened its dialogs
  ("as `decibell-capture` opens it"). The rewritten page must say so.
- Edited existing tests (`kit-toast-input`, the model live test, `stack_live`, the settings self-test and helper):
  every edit follows from the decision. No assertion was weakened beyond the change.

### (h) Unconfirmed

- Whether the new and changed self-tests pass (`shell-toast-place`, `settings-new-sign-in-banner`,
  `kit-toast-input`, `settings-crash-banner`): not run.
- The banner now stays for the rest of a session after any password sign-in by a second device, where the toast
  lasted 20 s. Self-tests that sign in a second device by password and then measure layout heights (voice grid,
  chat geometry) may see 36 px less. A full self-test run would confirm.
- If the core can deliver a `DevicesChanged{new_device}` after `LoggedOut`, the notice would sit in the signed-out
  store and show to the next account. Confirm with the core's ordering of the central close and the `LoggedOut`
  event.

---

## a15. The last few large animations stay encoded (`0a12756b`)

### (a) Verdict

**Built with differences.** The LRU, the eviction order, the per-file cap, the refusal path and the sign-out
wiring are correct.
- The memory accounting holds only for attachments. Remote pictures (GIF links, link previews) keep the slack of
  their `Vec`, so the real memory can be up to about twice the counted 32 MiB (S2). This is the note's own trap,
  handled for one of the two fetch paths.
- Small test gaps (m6, m7). No review-log entry.

### (b) Rules

| # | Rule | Status | Where |
|---|---|---|---|
| 1 | A third LRU of the encoded files over 4 MiB of pictures that decoded as an animation, from any source; 32 MiB in total; least recently shown dropped first; a file over 32 MiB never kept | met; real memory can exceed the budget, see S2 | `crates/decibell-chat-content/src/pictures/mod.rs:63` (`LARGE_ANIM_BUDGET`), `:341` (`with_limits(budget, budget)`), insert at decode `:809-813`, at reopen `:1143-1145`, `:1186-1191`; `Encoded::insert` evicts oldest-first, and an item over `max_item` is never inserted, so the one just inserted can't be evicted |
| 2 | "Shown" refreshes: the decode (any box size) and every reopen | met (broader: `fetch_now` and decodes of wanted but invisible keys refresh too) | insert = remove + re-add at decode; `get` refreshes at `:1136` (reopen), `:652`, `:672`, `:398` |
| 3 | Scrolled back, or shown again after its decoded entry was evicted, it plays without a fetch | met | `reopen_anim` `:1136-1165` (cached path); `queue` `:652`, `pump` `:672` |
| 4 | Large stills not kept | met | `decode_any` gives no animation for a single frame (`:1537-1538`); only an animation is inserted |
| 5 | Dropped past the budget, on refusal, at sign-out; not on leaving a channel, switching views or while hidden | met | `refuse` `:847`; `clear` `:952`; no other removal |
| 6 | Memory only | met | nothing written to disk |

**Byte accounting.** The store counts `Bytes::len()` of the shared buffer (`Encoded::insert`), so it is ≤ 32 MiB
by construction. A file of exactly 32 MiB is kept alone; one over 32 MiB is not kept and evicts nothing (tested).
Buffers are shared with the playing `FrameSource` (`anim.rs`: `bytes` is the same `Bytes`, the decoders read a
`Cursor` over a clone), so no copy is made. Off-screen entries are the only memory the store adds.

**"Just shown" in the code.** An entry is inserted when a decode finishes successfully for a key that is still
wanted (visible or not: overscan rows and a viewer neighbour count too), and when a reopen fetch brings the file.
Every `get` (decode queueing, reopen, Save or Copy) refreshes its place.

**Sign-out.** `install` observes `model.auth` and calls `Pictures::clear` when it goes from signed in to signed
out (`crates/decibell-chat-content/src/lib.rs:105-118`). `install` runs from `registry::init_features` after
`Model::init` (`crates/decibell-app/src/app.rs`), so the observer exists in the app. Every sign-out path flips
`is_authenticated` in `events/auth.rs:89` (the only caller of `Auth::logout`): our own Log out, `device_kept`,
`signed_out` and `password_changed` closed by central.

After `clear` nothing of the old account comes back:
- fetch jobs are drained, so `fetched` returns early;
- running decodes find no want, so there is no insert;
- reopen tasks are dropped with their `Anim` in `release`, which cancels them before their insert;
- `too_large` and `local_oversized` are cleared as well, which makes a14's "cleared at sign-out" true for the first
  time.

**Interaction with a14** (`29e3fe03`):
- `refuse` drops the source from the store.
- The reopen fetch no longer stores a source refused meanwhile, in either cache (`:1186`).
- A decode that fails for size never inserts.
- `fetch_now` can't return a refused source.

### (c) Open points and the choices taken

- 32 MiB total, with a per-file cap equal to the budget (recommended).
- Not cleared on leaving a channel or while the window is hidden (recommended).

Both are reasonable.

### (d) Findings

**Should fix**
- **S2. Remote animations keep up to twice what the budget counts.** For an attachment, `fetch.rs` shrinks the
  buffer (`crates/decibell-chat-content/src/pictures/fetch.rs:75-78`). For `Source::Remote` (`fetch.rs:84-93`) the
  `Bytes` comes from `decibell_unfurl::RemoteImages::fetch`, which returns `Bytes::from(body)`
  (`crates/decibell-unfurl/src/images.rs:104`).
  - `body` is a `Vec` grown chunk by chunk with `extend_from_slice` (`crates/decibell-unfurl/src/http.rs:394-420`),
    so its capacity is usually up to about twice its length.
  - bytes 1.12.1's `From<Vec<u8>>` keeps the whole capacity when `len != cap` (`bytes-1.12.1/src/bytes.rs:947-977`).
  - Example: a 4.1 MiB GIF from a link is counted as 4.1 MiB in `large_anims` (`mod.rs:810-812`) but holds 8 MiB.
    Seven of them read as about 29 MiB counted and hold about 56 MiB.
  - Rule 1 names GIF links and link previews among the sources, and the note's trap says "check … or the real
    figure can exceed 32 MiB".
  - Fix: `shrink_to_fit` in the remote branch too (or in `RemoteImages::fetch`).

**Minor**
- m6. The recency refresh of rule 2 isn't exercised. `large_animations_are_kept_within_their_budget_oldest_first`
  shows id 8 again, but id 8 is already the newest, so the order doesn't change. Showing id 3 again and then adding
  a new file (expecting 4 to go) would test it.
- m7. Rule 3's second path has no unit test: the decoded entry evicted, then `queue` / `pump` read `large_anims`
  (`mod.rs:652`, `:672`). Only the reopen path is tested.
- m8. `content-cache-bound`'s new assertion (`large_anims <= LARGE_ANIM_BUDGET`) holds by construction. It logs
  the value; that is what the note asked for.
- m9. No entry in the review log (CLAUDE.md "Workflow conventions").

### (e) Tests

| Named by the note | Present | What it asserts | Gaps |
|---|---|---|---|
| change `off_screen_gif_releases_source_and_kept_frames_and_restarts` | yes | not in `encoded`; `large_anim_bytes == big_len` before and after scrolling away; scrolling back makes **0** fetches; plays; advances past frame 0 | justified edit (`asks_before + 1` → `asks_before`) |
| `large_animations_are_kept_within_their_budget_oldest_first` | yes | eight 5 MiB files: exactly 30 MiB, ids 1-2 evicted and 3-8 kept, `encoded` empty, 8 fetches; showing 8 again: no fetch; showing 1 again: fetch and 3 evicted; 1 away and back: no fetch | m6 |
| `a_large_still_is_not_kept_with_the_animations` | yes | 5 MiB one-frame GIF and 5 MiB PNG: no animation, `large_anim_bytes == 0`, `encoded` empty | none |
| `an_animation_over_the_whole_budget_is_not_kept` | yes | a 33 MiB GIF plays, isn't kept, doesn't displace the 5 MiB one, and is fetched again on scroll-back | none |
| `clear_and_refuse_forget_the_large_animations` | yes | `refuse` drops exactly that source (TooLarge look); `clear` gives 0 and `(0, 0)` | none |
| sign-out calls `clear` | yes, `sign_out_clears_all_picture_caches` | through `install` and the auth store (alice): decoded, encoded, large, `too_large`, entries and playing all reset | it would fail without the wiring (good) |
| `content-cache-bound` | extended | logs and bounds the large store | m8 |
| `content-gif` (large GIF) | extended (`check_large_gif`) | 4 MiB + 64 KiB GIF uploaded and played; kept ≥ file size; scrolled away: stops; `FetchLog` cleared; back: plays, more than 3 frames advance, **0** fetches of that attachment; message deleted | none |

### (f) Documents

- FEATURES Attachments (6.6), PARITY 6.6 (`needs owner`, naming c8, which is unrelated and owner-only: right),
  HANDOFF a15 and audit2-b B-18 are updated and match the code.
- The module doc's "forgotten at sign-out" is now true.
- Review log missing (m9).

### (g) Scope

- All ten files belong to the change.
- The edit of an existing test is justified by the decision.
- Two small behaviour changes come with it, both in the direction of the decision:
  - `provide` now skips sources already in `large_anims`;
  - a reopen fetch no longer stores a source refused meanwhile, in `encoded` either.

### (h) Unconfirmed

- Whether the five unit tests and the two self-tests pass: not run.
- Whether `Source::Local` bytes handed to `provide` (upload previews, `UploadSource::Memory`) can carry spare
  capacity as well. That depends on how each caller builds its `Bytes`; I didn't trace them all.
