# Review `small`: T-6, T-10, T-11, T-12, T-14, a12, a24 (9)

Repository `/home/sun/Desktop/decibell`, branch `gpui-client`, head `8b96259a`. Read-only review: `git show`,
the files at HEAD, the vendored GPUI (`gpui-client/vendor/gpui-src`). Nothing was built or run. Two numeric checks
were made with small Python scripts in the session scratchpad, outside the repository (WCAG contrasts and colour
distances; a line-break estimate over the chat fixtures from the bundled fonts' advances and GPOS kerning, see
T-10). No file in the repository was touched.

Summary of verdicts

| Change | Commit | Verdict |
|---|---|---|
| T-6 Matinee's tracks | `5891046d` | built as decided |
| T-10 words, not break-all | `61d4f76e` | built as decided (the re-bless step is not recorded; by estimate no stored row changes) |
| T-11 real version on sign-in | `4098552f` | built as decided |
| T-12 Nocturne info colour | `b9e26688` | built with one difference (no record of the capture he asked to see first) |
| T-14 no mode badges | `f9f13d90` | built as decided |
| a12 4K120 note | `3860579f` | built as decided |
| a24 (9) 6-hour re-check | `f5ef36eb` | built as decided, with two rules untested and one unconfirmed Windows sleep edge |

No blocker found. No should-fix confirmed; one unconfirmed item (a24 on Windows) would be a should-fix if confirmed.

---

## T-6. Matinee's slider and threshold tracks (`5891046d`)

**(a) Verdict:** built as decided.

**(b) Rules**

| Rule (note "Change" / "Where and how") | Status | Where |
|---|---|---|
| New native token `track`; Matinee #d6d2de | met | `crates/decibell-theme/src/native.rs:443` `MATINEE_TRACK = Color(0xd6d2_deff)` |
| Dark themes: their `color_bg_lighter` (nothing changes) | met | `crates/decibell-theme/src/lib.rs:344-349` (`_ => self.palette().color_bg_lighter`) |
| A `ThemeId` method, not a `ThemeChromeStyle` field; not in `Tokens` | met | `lib.rs:344`; `crates/decibell-ui/src/theme.rs:110,143` (`color_track: hsla(id.track())` on `Theme`, `Tokens` untouched) |
| Every `Slider` uses it | met | `crates/decibell-ui/src/slider.rs:198` |
| Voice Activity Threshold bar uses it | met | `crates/decibell-settings/src/tabs/audio.rs:831` |
| Gallery swatch | met | `crates/decibell-ui/src/gallery.rs:183` |
| `generated.rs` and Matinee's `bg_lighter` not edited | met | only `native.rs` / `lib.rs` changed |

Pixel-for-pixel check of the dark themes: `Theme::new` takes `palette = id.palette()` and builds both
`Tokens::new(palette)` (so `color_bg_lighter = hsla(palette.color_bg_lighter)`) and
`color_track = hsla(id.track())`, which for every theme but Matinee is `hsla(self.palette().color_bg_lighter)`:
the same `Color` through the same conversion, so the same `Hsla`. There is one `Tokens` instance (no scoped
token sets that a slider could be drawn under). The three dark themes are unchanged.

"Generated the way the other tokens are": the Electron-derived palettes come from `generated.rs` (gen-theme,
not edited by hand) and the native ones are hand-written in `native.rs`. The track is a native-only override of
a generated theme, so it lives in `native.rs` and is reached through a `ThemeId` method, exactly as the note
prescribed (and as `chrome_style()` is). `gen-theme/check.sh` has nothing new to check. #d6d2de is no theme's
`--color-bg-*` (grep: only `native.rs:443`), so `theme_screens.rs`' rule holds.

Contrast (WCAG, computed): #d6d2de on Matinee's pane #f1eff5 1.302:1, on `bg_mid` #faf9fc 1.417:1, on cards
#ffffff 1.486:1 (old `bg_lighter` on the pane: 1.018:1). The test's 1.3 floor passes with 0.002 to spare.

**(c) Open points:** #d6d2de (recommended) taken; the audio attachment player's seek and volume tracks switched
too (recommended): `crates/decibell-chat-content/src/attachments.rs:1057,1099`.

**(d) Findings:** none. (Informational: the threshold bar's below-threshold level fill,
`color_text_muted.opacity(0.25)`, now sits on the darker track: fill against track 1.37:1 in Matinee, was 1.43:1.
Still visible; not a defect.)

**(e) Tests:** `the_track_shows_on_matinee_and_is_unchanged_elsewhere` (`lib.rs:824`): present; asserts equality
with `color_bg_lighter` for the three dark themes and ≥ 1.3:1 against `bg_dark`, `bg_mid`, `bg_light` for Matinee.
Fails with the change removed (1.02:1). Gap (accepted by the note, "by eye"): nothing checks that the slider,
threshold bar and audio bars draw `color_track`.

**(f) Documents:** FEATURES "Settings → Appearance" clause added; PARITY 9.3 Missing drops T-6, the test listed;
HANDOFF §6 a22 T-6 built; `audit2-themes.md` T-6 Fixed. All say what the code does.

**(g) Scope:** nothing outside the change.

**(h) Unconfirmed:** none.

---

## T-10. Message text breaks between words (`61d4f76e`)

**(a) Verdict:** built as decided. One step of the note (the stored-geometry re-bless and its review) is not
recorded; by my estimate no stored row's height changes, so nothing needed re-blessing.

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| `MESSAGE` = pre-wrap + `overflow-wrap: anywhere`, normal word break (equal to `PRE_WRAP`) | met | `crates/decibell-text/src/style.rs:182-186` (`PRE_WRAP` `:197-201` is field-for-field the same) |
| New `BREAK_ALL` = Electron's old message style | met | `style.rs:189-194` |
| Fidelity `body` cases map to `BREAK_ALL` | met | `crates/decibell-text/tests/common/mod.rs:115` |
| Profile fingerprints keep `BREAK_ALL` | met | `crates/decibell-home/src/profile/modal.rs:183` |
| Comment of `spaces_hang_and_words_break_as_css_says` rewritten, assertions unchanged | met | `tests/engine.rs:76` |
| Nothing changed in `rich.rs`, `row.rs`, the list | met | the only app user of `MESSAGE` is `rich.rs:433` |
| Re-bless `row-geometry.json` after reviewing the diff, then run unblessed | not recorded | `crates/decibell-chat/tests/data/row-geometry.json` last changed `e6773730` (2026-12-04) |

Measuring and drawing: a message row's height and its paint both come from one `Engine::rich_layout` call
(`rich.rs:255-275`), which builds every paragraph through `rich_paragraph` with the constant `Wrapping::MESSAGE`
(`rich.rs:433`); the paragraph cache and layout cache keys do not need the wrapping because it is one constant.
Pending rows use the same path (`rich_pending` style). The "(edited)" marker is part of the same paragraph
(`marker` argument, `rich.rs:305-315`, or its own line through the same builder, `:347-353`). Replies, notices and
cards use `NORMAL` / `TRUNCATE`, search bodies `BODY_WRAPPING`, the composer and the inline editor `PRE_WRAP`
(already word wrapping): none changed, and the composer now wraps as the sent message does. So measure and paint
cannot diverge by this change.

How the engine treats the cases asked about (read in `paragraph.rs:622-675` and `layout.rs:392-485`):
- A word longer than the line: no stored candidate on the line, `anywhere` set → cut where the line is full
  (`layout.rs:457-464`). A long word after other words: the last break candidate (the space before it) is
  taken first (`:449-456`), so the word starts the next line and is cut there, as CSS says.
- Long URLs: break only at Blink's normal ASCII pair-table opportunities, and anywhere when longer than the line;
  a URL shorter than a line now moves whole to the next line (as in Discord).
- CJK: UAX #14 in normal mode breaks between ideographs; unchanged from what `PRE_WRAP` (the composer) did.
- Emoji: inline boxes; UAX #14 allows breaks between emoji (ID / EB class); a run of emoji wraps between them.
- Resources: the emergency cut walks back usually once; layouts are cached; nothing per frame.

Selection and copy: copied text is built from the source (`RichLayout::copy_text` →
`decibell_richtext::plain::as_displayed_range`, `rich.rs:677-680`), never from line boxes, so it is unchanged
(no newline at a soft wrap, before or after). The selection highlight follows the new line boxes
(`selection_in_block` offsets painted per line); a wrapped line's hanging space belongs to the first line, as in
the composer. Double-click word selection is independent of line breaking.

Estimate of what the change does to the stored geometry (not a run): the newest 150 messages of `#general`
(`tools/dev/fixture.py`, same PRNG and draw order as `crates/decibell-chat/src/fixture.rs`) and the hand-written
`#clips` rows, laid out at the list's 850 px body width (920 − 12 − 38 − 12 − 8) at 14.5 px in Decibell Plex
(Pure Black, line 20.578125) and Decibell Sans (Nocturne / Matinee, line 21.015625). The break-all simulation
reproduces every stored height of the 24 multi-line plain rows in both families (e.g. id 9974: 5 lines in Plex =
139.390625, 6 lines in Mona = 161.84375, as stored). Under word wrapping no row gains or loses a line; the
tightest has 74 px left on its last line (Plex, id 9974), the hyphenated long word of `#clips` stays 2 lines.
So `chat-geometry` should pass against the 2026-12-04 file, and it also means `chat-geometry` contains no row
whose breaks changed: it cannot catch anything T-10-specific (none is possible, see above).

**(c) Open points:** fingerprints keep `BREAK_ALL` (recommended); the Chromium corpus not regenerated in words
mode (recommended "not now"). Both reasonable.

**(d) Findings**
- minor: the note's step 6 (re-bless and review the diff, then run `chat-geometry` unblessed) is not recorded in
  the commit, HANDOFF or PARITY; PARITY 6.1 still cites the pre-T-10 "2 of 2 after L-9" run. By the estimate
  above it should pass unchanged; one run of `chat-geometry` settles it.
- minor (test gap): `message_text_breaks_between_words` (`tests/engine.rs:98`) checks words-only breaks and a
  lone 200-character word, but not "words, then a word too long for the line": that the long word moves to the
  next line first and is cut there. The 276 `words` fidelity cases (Chromium) cover the mode in general.

**(e) Tests:** `message_text_breaks_between_words` present: every line ≤ 100 px + 1/64 and every line after the
first starts after a space or newline; a lone 200-char word wraps within the box; `BREAK_ALL` does break inside a
word. With the change removed the first block fails (break-all splits "streaming"). `line_breaks_and_heights_match_chromium`:
`body` still compared under break-all (unchanged meaning), `words` cases now describe messages. Existing test
edited: only a comment.

**(f) Documents:** FEATURES "Message list" clause; PARITY 6.1 lists the test, 9.3 drops T-10; HANDOFF built;
`audit2-themes.md` Fixed; `electron-quirks.md` #75. All accurate.

**(g) Scope:** `WordBreak::BreakAll`'s doc comment loses "message bodies": accurate now. Nothing else.

**(h) Unconfirmed:** that `chat-geometry` passes at scales 1 and 2 without a re-bless (estimate says yes; a run
confirms).

---

## T-11. The real version on the sign-in page (`4098552f`)

**(a) Verdict:** built as decided.

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| `AppVersion` global + `set_app_version`, exported | met | `crates/decibell-shell/src/auth.rs:94-101`; `lib.rs:40` |
| App injects `crate::VERSION` before the window | met | `crates/decibell-app/src/registry.rs:74` (in `init_features`, called at `app.rs:37` before the window opens) |
| Corner reads `Decibell {VERSION}`, same size, colour, place, sign-in and sign-up | met | `auth.rs:637-656` (one `AuthView`) |
| `VERSION_LINE` deleted, probe `auth-version` | met | `auth.rs:640`; no `0.6.8` left in `crates/` |
| Screens set a fixture version if none | met | `crates/decibell-shell/src/screens.rs:25-27` ("0.1.0") |
| No `decibell-release` dependency, no `CARGO_PKG_VERSION` in the shell | met | grep: none |

Where the version comes from, per build:
- Every app build (dev, release, ship, the self-tests' app processes): `decibell_release::VERSION`
  = `env!("DECIBELL_VERSION")`, baked by `crates/decibell-release/build.rs` from `electron-client/package.json`
  (today "0.9.4"; a build without it fails), re-exported as `decibell_app::VERSION` and injected in
  `init_features`. About and the device list read the same constant, so the three agree.
- Release candidates: PACKAGING says a candidate "carries the plain version (0.9.4)", so an RC shows
  "Decibell 0.9.4", as its About does.
- Capture tool, auth screens: `init_features` is not run (only for `--app` / `main-*`,
  `bin/capture.rs:171-178`), so `screens::signed_out` seeds "0.1.0": captures don't change per release.
- `decibell-app/tests/theme_screens.rs`, `pure_black_chrome.rs`, `toast_coverage.rs` call `init_features`, so
  their auth screens show the real version; they compare colours, not text, so nothing depends on it.
- Unit test: set explicitly; without the global the corner reads "Decibell".

**(c) Open point:** fixture "0.1.0" (recommended, matches About's fixture).

**(d) Findings**
- minor: `auth.rs:637-639` formats a new `String` on every render of the sign-in page (each keystroke in the
  form). Not a hot path; the global could hold the finished line.

**(e) Tests:** `sign_in_corner_shows_the_app_version` (`auth.rs:667`): present; without the global "Decibell",
with "1.2.3" "Decibell 1.2.3". Probe texts are thread-local (`decibell-harness/src/probes.rs:34-39`), so parallel
unit tests can't disturb it. `shell-signout` extended: the corner must equal "Decibell " + the `AppVersion` the
app set (fails if the app never sets it). Both fail with the change removed.

**(f) Documents:** PARITY 9.3, HANDOFF, `audit2-themes.md` Fixed, `electron-quirks.md` #76. FEATURES optional,
not done. Accurate.

**(g) Scope:** nothing outside the change.

**(h) Unconfirmed:** none.

---

## T-12. Nocturne's info toast colour (`b9e26688`)

**(a) Verdict:** built with one difference: the decision said "show him a capture before it lands"; the commit
and HANDOFF record the recommended lilac as built, with no capture recorded. The owner built it himself, so this
is his call; c1 (by eye) still names it.

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| Native `NOCTURNE_INFO` #bdbcfd | met | `crates/decibell-theme/src/native.rs:446` |
| `ThemeId::info()`: Nocturne → it, else `color_accent_bright` | met | `lib.rs:352-357` |
| `Theme::color_info` | met | `crates/decibell-ui/src/theme.rs:112,144` |
| Info toast uses it (badge, fill tint, outline) | met | `crates/decibell-ui/src/toast.rs:422` → `tone` feeds badge `:479/:492`, fill `:431`, outline `:432-436` |
| `color_accent_bright` not changed; outline opacity 0.58 kept | met | |

Colour checks (WCAG; Nocturne card fill = mix(#15121a, tone, 6 %), glyph cut-out #0f0d13):
lilac badge on card 9.38:1, glyph on badge 10.83:1, 58 % outline on card 4.07:1, title #f7f6fa on the card
15.55:1. Distance from warning #f7a062: hue 241° vs 25° (144° apart), CIE76 ΔE 78 (the old gold was ΔE 29 and
15° away). From success #65d097: 93°, ΔE 77; from error #f0767e: 115°. Pure Black, OLED and Matinee unchanged
(info = their `accent_bright`, asserted by the test).

**(c) Open point:** #bdbcfd (recommended).

**(d) Findings**
- minor (documents): HANDOFF §6 a22 T-12 replaced "show him a capture before it lands" with "built … with
  recommended lilac"; no capture (`toasts-main` / `toasts-dialog` Nocturne) is recorded in `docs/captures.md` or
  the HANDOFF. Harmless if he looked; the record doesn't say.

**(e) Tests:** `info_is_apart_from_warning` (`lib.rs:862`): outside Nocturne `info() == accent_bright`; in every
theme hue(info) ≥ 60° from hue(warning). Fails with the change removed (gold is 15° from orange).

**(f) Documents:** FEATURES "Toasts" (info colour per theme); PARITY 9.3 (now `needs owner`, all its Missing
items built, c1 named: consistent with the file's header) and 9.15; HANDOFF; `audit2-themes.md` Fixed.

**(g) Scope:** nothing outside the change.

**(h) Unconfirmed:** whether he saw the captures before it landed.

---

## T-14. Remove the DARK / LIGHT badges (`f9f13d90`)

**(a) Verdict:** built as decided (the OLED badge removed too, the recommended open-point choice).

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| `mode` deleted | met | `crates/decibell-settings/src/tabs/appearance.rs` (no `mode`) |
| Bottom row: the name only, left, truncated, `min_w_0` | met | `appearance.rs:178-182` |
| `ThemeMode` import dropped (`FontRole` still used: `:228`, `:327`, `:332`, `:399`) | met | `appearance.rs:15-18` |
| Card keeps its size | met | `.h(px(132.))` `:162`, preview 76 px, `mt_auto` row |

The name row is a column-flex item stretched to the card's width, so `truncate()` still has a definite width.

**(c) Open point:** the OLED badge removed as well (recommended).

**(d) Findings:** none.

**(e) Tests:** none new (note: none needed); probes `theme-card:<id>` unchanged.

**(f) Documents:** FEATURES Appearance ("preview and the name"), PARITY 9.3, HANDOFF, `audit2-themes.md`,
`captures.md`, `electron-quirks.md` #74. Accurate.

**(g) Scope:** nothing outside the change.

**(h) Unconfirmed:** none.

---

## a12. 4K at 120 fps stays offered, with a note (`3860579f`)

**(a) Verdict:** built as decided.

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| Text under Advanced's "Frame rate (fps)" exactly as Change 1 | met | `crates/decibell-voice/src/go_live.rs:46` (`FPS_NOTE`), `:1435`, `:1518` |
| Shown iff Source + 120 + planned encoder hardware with ceiling ≥ 3840×2160 | met | `crates/decibell-voice/src/codecs.rs:113-118` |
| Linux any hardware encoder: shown | met | ceiling 3840×2160 on every Linux codec |
| Windows: HEVC / AV1 yes, H.264 (1440p ceiling) no | met | `max_width >= 3840` test; planned = first cap for Auto |
| Not for 720p/1080p at 120, Source ≤ 60, software-only | met | predicate; `hardware` required |
| Not before the probe / no planned encoder | met | `self.loaded &&` and `planned(...).is_some_and` |
| Muted `hint_text`, both layouts | met | both layouts draw `advanced_panel` and gate on `self.advanced` (`go_live.rs:377-380`, `:1302-1319`, `:1390-1392`) |
| Nothing in the core, the offer or what is encoded | met | only the dialog |
| Screen `go-live-4k120` with a `source-120` pseudo-preset | met | `screens.rs:111`; `fixture.rs` `Scene::GoLive` |

**(c) Open points:** wording as recommended; both systems; Advanced only (a saved Source + 120 with Advanced
collapsed shows no note); muted style. All the recommended choices.

**(d) Findings:** none.

**(e) Tests:** `the_4k_120_note_follows_the_planned_encoder` (`codecs.rs:197`): unloaded → no; Linux-like →
yes for Source/120, no for Source/60, 1080p/120, 720p/120; Windows-like (H.264 1440p first, HEVC 4K) → no on Auto,
yes with HEVC pinned; software-only → no. Matches the note's list. `voice-golive-dialog` extended: pins hardware
caps, clicks Source and 120, waits for the probe text = `FPS_NOTE`, clicks 60, waits for it to clear (probe
`go-live-fps` added to the segmented control for this). Screen added. The existing test's description string was
extended, nothing loosened.

**(f) Documents:** FEATURES Go Live clause; PARITY 8.2 (now `needs owner`, c3 named; Missing dropped; tests
listed); HANDOFF §6 (a) a12 built and c3 "pick Source and 120: the note shows". Accurate.

**(g) Scope:** the `.probe("go-live-fps")` (probes compile out of ship builds). Nothing else.

**(h) Unconfirmed:** none.

---

## a24 (9). The update check repeats every 6 hours (`f5ef36eb`)

**(a) Verdict:** built as decided. Rules 5 and 6 have no test; one sleep edge on Windows is unconfirmed.

**(b) Rules**

| Rule | Status | Where |
|---|---|---|
| 1. `RECHECK_EVERY = Some(6 h)`; after every check ends (first, timed, Check now, Try again, any result) the next is 6 h later | met | `crates/decibell-release/src/update.rs:40`; `crates/decibell-app/src/updater.rs:264-272` |
| 1. One timer; re-arming replaces (cancels); Check now moves the next to 6 h after it | met | `updater.rs:189-198` stores the `Task` in `Installed.timer` (drop = cancel); `check_from` clears it on start `:244` |
| 2. One check each time, no retry / backoff / polling; a cut download resumes at the next check | met | `timed_check` → `check_from(Origin::Timer)` once; nothing re-arms but the check's end |
| 3. A found update shows as at start | met | same `UpdateStore` path |
| 4. Wake: if a check runs nothing; ≥ 6 h (or none ran) → 30 s; else what is left; clock back → full 6 h; one check at most | met | `updater.rs:217-226`; `update.rs:49-55` (`(every - s).max(at_least)`; `duration_since` error → `unwrap_or_default()` → 0 → 6 h) |
| 5. Self-update + Downloaded: timed check sends nothing, re-arms; Check now still checks | met | `updater.rs:202-213` |
| 6. Timed check error after Available / Downloaded: keep it, log the error; a user's check reports errors | met | `updater.rs:245-255` |
| 7. Disabled never arms; feed address untouched | met | `:113`, `:220`; `update.rs` `Settings::for_profile` unchanged |
| dev env `DECIBELL_TEST_UPDATE_RECHECK_MS` / `_WAKE_MS`, pipe `update-wake` | met | `updater.rs:146-160`, `dev.rs:197-201` |

**What "wake handling" is, exactly**
- How the client learns of a wake: GPUI's `App::on_system_wake` (`vendor/gpui-src/crates/gpui/src/app.rs:1937`).
  Linux: logind's `PrepareForSleep(false)` on the system D-Bus, read by GPUI's power listener
  (`gpui_linux/src/linux/platform.rs:266-290`, a smol task started by `start_power_listener`, `:171-186`).
  Windows: `WM_POWERBROADCAST` / `PBT_APMRESUMEAUTOMATIC` on GPUI's platform window
  (`gpui_windows/src/platform.rs:1439`), registered with `RegisterSuspendResumeNotification` (`:888-895`).
- What it adds: nothing at the platform level. GPUI's `new_app` (`app.rs:1003-1186`) registers
  `platform.on_system_wake` unconditionally, which starts the logind listener (Linux) / the resume notification
  (Windows) for every app, and the client already subscribes for auto-away (`decibell-platform/src/session.rs:28`)
  and the chat list (`decibell-chat/src/list/view.rs:342`). The updater adds one closure to GPUI's wake observer
  set (`SingleSubscriberSet`, a `BTreeMap` of many subscribers), held by `Installed._wake`. No new bus
  connection, thread, timer or wakeup at rest.
- Side cost of re-arming: dropping the stored task cancels it, but the platform timer underneath (Linux: an entry
  on GPUI's calloop timer thread; Windows: a thread-pool timer) still expires at its old deadline and does
  nothing (`platform_scheduler.rs:129-149`: the timer's runnable only sends on a closed oneshot). So each "Check
  now" or wake leaves at most one no-op wakeup, about 6 h later. Not a polling timer.
- The timers across a suspend: Linux's is calloop on `Instant` / epoll timeouts (CLOCK_MONOTONIC: does not advance
  while suspended), so the wall-clock re-arm on wake is what makes it right. Windows' is a relative
  `SetThreadpoolTimer` (`gpui_windows/src/dispatcher.rs:73-89`); whether it counts time asleep is not settled by
  anything in the repository (see Unconfirmed).

What happens when:
- a check is already running: a timed check finds `busy`, does not start and does not re-arm (the running check
  re-arms at its end); a wake does nothing; Check now does nothing.
- an update is downloaded (self-update): the timed check is skipped and re-armed 6 h on; a wake arms a timer whose
  check is skipped the same way; Check now still checks.
- the feed is unreachable: "Couldn't check: …" (`Error`) as today, unless a timed check follows an Available /
  Downloaded result, which is kept and the error logged; the next attempt is 6 h later. A 404 (no native release:
  every candidate today) is `NotAvailable`, "up to date".

**(c) Open points:** skip while Downloaded (recommended), keep the found update on a timed error (recommended),
`WAKE_CHECK_DELAY` 30 s (recommended), GitHub assumptions not gathered now (recommended). Taken as recommended.

**(d) Findings**
- minor (test gap): rules 5 and 6 have no test. Nothing exercises "timed check skipped while Downloaded" or "timed
  error keeps Available / Downloaded"; the four e2e cases cover interval, Check now, error-then-wait and wake. The
  note's Tests did not name these, but they are the two rules that keep the Restart chip and a found update on
  screen.
- minor (test gap): e2e case 11 (`packaging/tests/release_e2e.py:415-445`) drives the wake path only with no
  previous check (`since = None` → 30 s) and right after a check (no fetch). The branch "a check ended more than the
  interval ago → 30 s" is covered only by the pure `next_check_in` unit test, not through `on_wake` and
  `last_check_end`.
- minor: `updater.rs:240-242`: a timed check that does not start for a reason other than `busy` (the
  `decibell-update` thread failed to spawn, `update.rs:204-207`) returns without re-arming, so automatic checks
  stop until a wake or Check now. Very unlikely.
- minor: during a timed check in notify-only mode the store goes Available → Checking → Available (on error) or
  the new result: About's found-update line is replaced by "Checking…" for the length of the check every 6 h. Rule
  6 covers only the error; noted for completeness.
- minor (documents): the note's owner check (leave a candidate running across a night's sleep, one `[update]`
  check after waking) was not added to HANDOFF §6 (c) c15, and there is no Windows owner step for it
  (`docs/windows-owner-checks.md`); given the Windows timer question below, it is the only place this gets
  checked.

**(e) Tests:** `next_check_in_counts_from_the_last_check` (`update.rs:757`): `RECHECK_EVERY == Some(6 h)`,
`WAKE_CHECK_DELAY == 30 s`, None → 30 s, 0 → 6 h, 1 h → 5 h, 6 h and 9 h → 30 s, 5 h 59 min 50 s → 30 s.
`release_e2e.py` cases 8-11 (`:362-445`) run a `dev` build against `FakeGitHub` on loopback
(`DECIBELL_TEST_UPDATE_ORIGIN = gh.server.origin`): no test contacts GitHub or a real feed. Case 9 fails if timers
multiply (a second chain fires 0.7 s after the Check now). Case 8 asserts exactly 3 fetches ≥ 1.4 s apart; case
10 two fetches with two errors ≥ 1.4 s apart. Existing cases untouched (`FakeGitHub` gained `feed_times` and a
`feed_status` defaulting to 200).

**(f) Documents:** FEATURES Auto-update native clause; PARITY 9.11 (tests listed, `needs owner` with c15);
PACKAGING "When" and §11 item 8; HANDOFF §6 (a) built. Accurate (PACKAGING's "the remaining duration otherwise"
omits the 30 s floor; trivial).

**(g) Scope:** the first check now arms only if no timer is stored, no check has ended and none runs
(`updater.rs:113-120`): needed for the single-timer rule. Nothing else.

**(h) Unconfirmed**
- Windows, timer at resume (would be should-fix if confirmed): if a relative thread-pool timer counts time asleep
  (kernel relative timers run on interrupt time, which includes sleep; not verified here), a 6 h timer that ran out
  during a sleep fires as the machine resumes. If its runnable reaches the UI thread before
  `PBT_APMRESUMEAUTOMATIC`, `timed_check` starts a check before the network is back; the wake handler then finds
  `busy()` and returns (`updater.rs:220`), the check fails ("Couldn't check" unless an earlier result is shown) and
  re-arms 6 h: exactly what the note's trap "don't check the instant the machine wakes" warns against. On Linux the
  same can only happen if the monotonic deadline falls in the second or so between resume and logind's signal.
  Confirm with a Windows owner step (sleep past the interval, read the log), or close it in code: record the wall
  clock at `arm` and, in `timed_check`, treat a timer that fires well past its wall-clock deadline as a wake (arm
  `WAKE_CHECK_DELAY` instead of checking).
