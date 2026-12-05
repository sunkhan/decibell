# voice-ui: review of a2, a3, a4, a5, a7, T-9 (head 8b96259a)

Read-only review. Nothing built or run; every statement below is from reading the code at HEAD, the commits
(`6b5ef8f3`, `c87ad25f`, `928b754d`, `8b1d5abf`, `4e2d7c35`, `882855db`), the note
`gpui-client/docs/decisions-2026-12-05/voice-interface.md` and `gpui-client/HANDOFF.md` §6 (a).

Summary: all six are built as decided. No blocker, no should-fix. 13 minors (test gaps, document gaps, one
reading of rule 7 in a2 that follows the note's "Where and how" rather than its "Change"). The gate is untouched
(a7): over the whole range `41e640aa^..8b96259a`, `capture_chain.rs` changed only in a5 (one doc-comment line and
one test assertion), `voice_gate.rs` not at all, and a7's `auto_sensitivity_tests.rs` edit is comments plus the
`#[ignore]` reason string.

---

## a2. The voice grid reserves tiles (`6b5ef8f3`)

### (a) Verdict
**Built as decided, with one difference** in rule 7's ordering (below, minor 1). The list rows put the quality and
"Watching" on a second line under the name rather than after it on the same line (a look, owner's c1).

### (b) Rules

| Rule | Status | Where |
|---|---|---|
| 1. Floor C′ = max(C, [P>0]+[S>0]) | met | `layout.rs:140-141` |
| 2. People's reserve R | met | `layout.rs:140`, `:142` |
| 3. Streams: S ≤ room → S tiles; else room−1 tiles + "+N streams", N = S−(room−1) | met | `layout.rs:143` |
| 4. People room; "+N more" with N = P−(room−1); room 1 and P≥2 → "+P more" listing everyone | met | `layout.rs:144-146`; `people.rs:81-83` (`hidden()` with nobody shown = whole roster, us included) |
| 5. Reading order streams, "+N streams", people, "+N more"; one size; `fit_grid` given the total | met | `pane.rs:539-563`; `layout.rs:147-148` |
| 6. Watched streams keep tiles first, then server order; tiles and hidden list in server order | met | `layout.rs:168-194` (`split_streams`), `pane.rs:242-245`, `:276-279` |
| 7. Us kept first when pinned overflow; no swap / no timer with 0 person tiles; "+N more" green while someone in it talks | met / partly | `layout.rs:260-267` (only us is moved; see minor 1), `layout.rs:313` (`slots == 0` → `Idle`), `tiles.rs:779-785` unchanged |
| 8. "+N streams" tile: frame of "+N more", ≤3 stacked avatars, "+N" / "stream(s)", tooltip "N more stream(s) in <channel>", counts via `Regional` | met | `tiles.rs:1060-1150` (`grouped` at `:1085`, tooltip `:1113`) |
| 8. Tab stop; click / Enter / Space toggle a list above; the dismissing press doesn't reopen | met | `tab_stop` (`tiles.rs:43-46`, `tab_index(0)`; GPUI's keyboard click reaches `on_click`, `vendor/gpui-src/crates/gpui/src/elements/div.rs:3149-3180`), `press_closed` guard as in `OverflowTile` |
| 8. Heading "N STREAMS IN <CHANNEL>" | met | `tiles.rs:1168-1183` (Regional) |
| 8. Row: avatar, "<nickname>'s screen" / "Your screen", quality text, "Watching" | met | `tiles.rs:1189-1330` (`display_name` for the nickname) |
| 8. Row click = tile click (focus / switch) | met | row `on_click`, same condition as `tiles.rs:649-653` |
| 8. "Watch too" while another stream is watched | met | `watch_too` (`can_watch && !watching && !own && watching_others`; own streams get Preview on the tile, so no Watch too, as the tile) |
| 8. Undecodable stream dimmed, "Can't play <codec>", no click | met | `.when(!can_watch, opacity 0.5, cursor_not_allowed)`, click only `.when(can_watch)` |
| 8. Right click on a watched row → stream menu | met | `.when(watching, on_mouse_down(Right) … open_stream_menu)` |
| 8. Any action closes the list | met | `set_open(false)` in each handler |
| 8. No Viewer, no thumbnail | met | `StreamOverflowTile` holds neither; avatars only |
| Probes `streams-overflow-tile`, flag `streams-overflow-list`, `hidden-stream-row:<uid>` | met | `tiles.rs` render, `Drop` clears the flag |
| `set()` notifies only when more than the width changed | met | `StreamOverflowTile::set` (same `only_width` pattern) |
| Cached at the tile size | met | `pane.rs:548-552` |
| Never `stop_watching` from the layout | met | `pane.rs` only drops tiles; `voice-grid` asserts perf4 stays watched with no tile (`grid.rs:231-234`) |
| Counts derived once (`streams_more` = hidden count; People's overflow = `people_more`) | met by construction | `split_streams` hides `streams.len() − stream_slots`; `place` overflows iff `slots < roster.len()` iff `people_more` |
| Self-test reads `layout::stage`, doesn't recompute | met | `grid.rs:89-99` |

Arithmetic checked by hand at the boundaries (all give total ≤ C′ and no underflow: `room ≥ 1` whenever S > 0,
`people_room ≥ 1` whenever P > 0): S=0/P=0 and S=0/P=1 → alone; S=0, P=C → C people, no "+N more"; P=C+1 → C−1 +
"+N more"; S=C−1, P=1 → C−1 + us; S=C, P=1 → C−2, "+2 streams", us; S=2, P=1, C=1 → "+2 streams" + us; S=3, P=0,
C=4 (stores racing) → 3 streams; S=5, P=0, C=4 → 3 + "+2 streams"; S=100, P=100, C=12 → 10, "+90 streams",
"+100 more". The note's worked table (6 rows) all hold. `stage_modes` asserts unchanged and still true.

Resources: no new timer (one removed: `check` with 0 slots returns `Idle`, and the pending timer drops itself on its
next fire); the new tile has no animation, renders only on notify (cached view), `relayout` still runs only from
store observers and size changes; hidden streams get no viewer and no thumbnail.

### (c) Open points and the choice taken
1. One people tile with P ≥ 2 → "+P more" listing everyone, us included. Recommended choice taken.
2. Pinned overflow → us first. Taken, but only us is moved; see minor 1.
3. Watched first, then server order; own stream not pinned. Taken.
4. "+N streams" looks like "+N more", accent outline only while open. Taken.
5. Floor of two tiles below 800 × 600. Taken (`layout.rs:141`).

### (d) Findings
- **minor 1** `layout.rs:260-267`. Rule 7 / open point 2 say "our own tile is kept first, then streamers in roster
  order"; the code swaps only us into the last kept slot, so the other pinned people keep the reconcile order
  (previous layout's people first, then pinned in roster order). Example: slots 2, pinned {us=3, A=2, B=4}, previous
  shown [4] → kept [4, 3], not [3, 2]. This is exactly the note's own "Where and how" item 4 ("People in place stay
  in place; only the tile that was being cut changes"), so the note contradicts itself and the code followed the
  implementation recipe. Only the 1-slot case is unit-tested (`reconcile_keeps_us_when_pinned_people_overflow`).
- **minor 2** `selftests/grid.rs:197-239`. The new case sets the sidebar to 480 and puts back 240 (the default), not
  the width it found; a failure between those lines leaves 480 in the test profile's `ui.json`.
- **minor 3** test gaps: nothing exercises Enter / Space on the "+N streams" tile or a row, "Watch too" from the
  list, a right click on a watched hidden row, a blocked row, the list's contents (two rows, the "Watching" label
  after returning to the grid), or watched-first in the drawn grid (only the pure `split_streams` unit test).
- **minor 4** documents: PARITY 7.3 now points the owner at "HANDOFF §6 c1 (the grid, "+N streams" tile / list and
  dock by eye)", but c1 (`HANDOFF.md:2062-2070`) doesn't mention the "+N streams" tile or its list; the HANDOFF a2
  entry doesn't name the commit as the note asked.
- **minor 5** (pre-existing, outside the change) `tiles.rs:861`: the people list's heading formats its count by
  hand (`"{} MORE IN {}"`, no `Regional`). a2 makes this list "everyone" whenever one people tile is left.

### (e) Tests
| Named by the note | Present | Asserts | Fails without the change? |
|---|---|---|---|
| `a_tile_is_always_kept_for_people` | yes, `layout.rs:476` | (3,0,0,true), (2,2,0,true) at C=4 | yes (old code: no people flag, 4 streams) |
| `streams_past_the_grid_go_into_plus_n_streams` | yes, `:485` | (2,4,0,true), total 4, `fit_grid(4)` | yes |
| `the_smallest_stage_has_both_kinds` | yes, `:495` | C=1 → Grid, 1 stream, "+2 more" | yes (old: 0 people, no flag) |
| `at_800_by_600` | yes, `:502` | (2,0,1,true,2 cols), (0,2,0,true,1 col) | yes (second case) |
| `split_streams_keeps_watched_streams_first` | yes, `:510` | `([1,4],[2,3])` | yes |
| `reconcile_keeps_us_when_pinned_people_overflow` | yes, `:515` | `[3]` | yes (old: `[2]`) |
| `no_swap_without_a_person_tile` | yes, `:522` | `Idle` | yes (old: `Wait(3 s)`) |
| `voice-grid` "streams fill the grid" | yes, `grid.rs:195-239` | drawn [MoreStreams, More], 1 column; list opens; perf4's row focuses perf4; Escape back; perf4 still watched | yes |
Existing tests edited: the four `reconcile` calls gained `None` (signature only); `check()` reads
`want.streams_more` / `want.people_more` instead of recomputing (asked by the note); the "not reached here" note
removed (asked). Nothing loosened.

### (f) Documents
FEATURES 7.3, PARITY 7.3 (partial → needs owner, c1), HANDOFF a2, audit2-c C-1: say what the code does, except
minor 4. "At 800 × 600 with the default sidebar the stage holds 2 × 2 tiles" is the note's arithmetic, unconfirmed
by a test (below).

### (g) Scope
Only a2's files. No unrelated behaviour change found.

### (h) Unconfirmed
- The 800 × 600 numbers (stage 494 × 326 default sidebar → 2 × 2; 254 × 326 at 480 → 1 × 2): `voice-grid`'s log
  confirms them; the "streams fill the grid" case fails if the second is wrong, nothing fails if the first is.
- A watched stream that regains a tile gets a fresh `Viewer`; that its picture comes back (keyframe) relies on the
  hub, as when the window is restored (`voice-watch-hidden`); not checked after the new case.

---

## a3. Studio Mode's dimmed switches become inert (`c87ad25f`)

### (a) Verdict
**Built as decided.**

### (b) Rules
| Rule | Status | Where |
|---|---|---|
| In Studio Mode a click / Enter / Space on Echo Cancellation, Automatic Gain Control or any Noise Suppression segment saves and sends nothing | met | `audio.rs:1135-1139`, `:1145-1149`, `noise_suppression_card` `on_change` gated by `processing_change`. Every input path (mouse and keyboard click) ends in the one `on_click` → handler: `Switch` `toggles.rs:106-107`, `SegmentedControl` `toggles.rs:383-384`, GPUI keyboard click `div.rs:3149-3180`; no row-level click in `ToggleRow` (`rows.rs:79-122`); no internal selection state in the segmented control |
| Drawn state stays the saved value; drawing unchanged (45 %) | met | values drawn from `s.aec` / `s.ns` / `s.agc`; `.opacity(0.45)` at `:1131` unchanged; no `.disabled()` |
| Studio off: works as before | met | `processing_change(false, x) == Some(x)` |
| `actions::voice::set_*` left unguarded | met | untouched |

### (c) Open points
1. Inert handlers (tab stop and pointer kept), like the auto-sensitivity switch. Taken.
2. Keyed on the saved setting (`s.studio_mode`, `audio.rs:1053`), not `studio_active`. Taken.
3. No extra tooltip. Taken.

### (d) Findings
- **minor 6** `selftests/studio.rs:294-307` compares the saved values only after all four clicks. NS is clicked to
  0, then to 2: had the profile been at Enhanced (2) already, an ungated NS handler would end where it began and
  pass. With the default Standard (1) it discriminates; AEC and AGC each flip once and always discriminate.
- **minor 7** no keyboard test (Space / Enter on a focused switch or segment). By the code above the keyboard goes
  through the same gated handler, so this is a gap, not a defect.
- **minor 8** `docs/FEATURES.md` 7.12: "While the engine runs it: … Echo Cancellation, Noise Suppression,
  Automatic Gain Control and the auto-sensitivity switch are drawn dimmed and take no clicks". Dimming and
  inertness follow the saved setting, so they also hold outside a session and in the C-23 corner (setting on,
  engine mono), which the note's Traps call out. The sentence frame was there before; a3 extended it.

### (e) Tests
`the_processing_controls_change_nothing_in_studio_mode` (`audio.rs`): the helper, bool and level, both states;
it can't catch a handler that skips the helper (the self-test does). `voice-studio` extended as the note asked
(minor 6). `STUDIO_ABOUT` updated. No existing assertion changed.

### (f) Documents
FEATURES 7.12 (minor 8) and 9.5, PARITY 7.12 / 9.5 (partial → needs owner, b5 / b11), HANDOFF a3, audit C-25 /
D-18: consistent with the code.

### (g) Scope
Clean. Nothing heard changes (no setting reaches the engine in Studio Mode by a click; a mic-test restart that such
a click used to cause no longer happens).

---

## a4. No "You're muted" bubble in fullscreen without Speak (`928b754d`)

### (a) Verdict
**Built as decided.**

### (b) Rules
| Rule | Status | Where |
|---|---|---|
| Bar draws the bubble only for `muted_speaking && !speak_blocked`, computed as the user panel does | met | `focus.rs:517`, `:542`, `:786` |
| One shared rule, not a copy | met | `user_panel.rs:133-147` (`speak_blocked`, `shows_muted_bubble`), used at `user_panel.rs:306-308` and `focus.rs:517`, `:542`; exported `lib.rs:59` |
| DM call unchanged | met | `connected()` is `None` in a call → not blocked |
| Probe `fs-muted-speaking-shown` | met | `focus.rs:543` |
| Unloaded community counts as blocked | met | `channel_permission` unchanged |
The added `fullscreen &&` in `focus.rs:542` only affects the probe flag: the bar and its bubble are inside
`.when(fullscreen, …)` (`focus.rs:750`), so nothing drawn changed outside fullscreen.

### (c) Open point
1. The bar's and dock's mute buttons left without the blocked look. Taken (as recommended; not decided).

### (d) Findings
- **minor 9** `gpui-client/docs/audit2-verify.md:258-263` (L-14) still opens "Without Speak the bar's bubble
  shows" and ends "5 of 5 on the private display", with "updated by a4" spliced in between: it reads as if the
  reversed step 1 passed 5 of 5.

### (e) Tests
`the_muted_bubble_needs_speak` (pure rule, 4 cases). `voice-fullscreen-bubble` step 1 reversed as the note asked
(`gates.rs:262-286`): after the core hears muted speech and the overlays are up, it polls for the rest of the
2.8 s that neither `fs-muted-speaking-shown` nor `user-panel-muted-speaking` is set. With the condition reverted
the bar's flag is set while the overlays are up, so it fails. Steps 2 and 3 unchanged. The old assertion
"without SPEAK the bar's bubble shows" was removed: that is the decision.

### (f) Documents
FEATURES 7.14 and 8.4, PARITY 7.14 / 8.4 (partial → needs owner), HANDOFF a4, audit C-35 / D-6: true.

### (g) Scope
Clean.

---

## a5. Clipping: the counting stays, the text is corrected (`8b1d5abf`)

### (a) Verdict
**Built as decided.**

### (b) Rules
| Rule | Status | Where |
|---|---|---|
| Counting unchanged | met | `capture_chain.rs`: one doc-comment line and one test assertion only |
| Tooltip by Input Volume, test `> 1.0`, the note's two texts | met | `audio.rs` `CLIPPING_TIP_RAW` / `CLIPPING_TIP_GAIN`, `clipping_tip`, used at `audio.rs:788` from `self.shown.input_volume` (saved, rounded to 1 % by `set_input_volume`, so 1.0 is exact) |
| Texts shared with the self-test | met | `pub(crate)` consts imported in `selftests/clipping.rs:29` |
| No count / number formatted by hand | met | no counts in the texts ("0 dBFS" is a fixed unit) |

### (c) Open points
1. Wording as written. Taken. 2. No core split of the causes. Taken.

### (d) Findings
- **minor 10** `selftests/clipping.rs:279-335`: the new steps set Input Volume to 50 % and 150 % (saved settings)
  and restore 100 % only at the end; a failure in between leaves the test profile at that volume for the next
  test that uses it.

### (e) Tests
`the_clipping_tip_follows_input_volume` (0.5, 1.0 → raw; 1.01, 2.0 → gain): fails with a wrong threshold. Core
`clip_detector_ignores_stray_samples_and_holds_clipped_bursts` gains "full scale at gain 0.5 still counts" (it
documents existing behaviour, as the note intended; it passes with or without a5). `settings-audio-clipping`:
50 % + 1.6-amplitude tone → badge with the raw text; 150 % + 0.75 tone → badge with the gain text; 100 % + 0.75 →
none; both texts matched exactly, so a wrong choice of text fails. `no_clipping_badge` now checks neither text is
shown (needed: two texts now). No existing assertion weakened.

### (f) Documents
FEATURES 7.15 matches the detector (|s| ≥ 32,605 at ≤ 100 %, or after Input Volume above it). PARITY 7.15 →
`done`; correct only if the extended self-test passed on the head (unconfirmed below). HANDOFF a5, audit C-37 fine.

### (g) Scope
Clean. Nothing heard changes.

### (h) Unconfirmed
PARITY 7.15 `done` requires `settings-audio-clipping` (new steps) to have passed on the head: the run log would
confirm.

---

## a7. Automatic input sensitivity: the texts, not the gate (`4e2d7c35`)

### (a) Verdict
**Built as decided**, plus the bar caption the note left to ask about (open point 2).

### (b) Rules
| Rule | Status | Where |
|---|---|---|
| Description: Studio text first; NS Off → the loudness text; otherwise unchanged | met | `audio.rs:407-428`, used at `:1061`, `:1075` |
| Probe `audio-auto-sensitivity-text` | met | `audio.rs:1062` |
| FEATURES 7.5 rewritten as the note's text | met | `docs/FEATURES.md` Input modes row |
| Gate, thresholds, tests' behaviour unchanged; ignored test stays ignored | met | no line of `capture_chain.rs` (`TxGate`) or `voice_gate.rs` moved in the range; `auto_sensitivity_tests.rs` diff is comments and the `#[ignore = …]` string |
| Redraw follows a change of suppression | met | `s.ns` in `Shown`, observer compares `Shown` |

### (c) Open points
1. Wording as written. Taken.
2. Bar caption with NS Off: **built** ("Bar turns green when your mic opens", `audio.rs:960-964`); the note said
   "not in his answer: ask". The owner built it himself, so it is his choice; recorded here.
3. Standard description left as is. Taken.

### (d) Findings
- **minor 11** the caption change (`audio.rs:960-964`) has no test: the unit test covers only the description and
  `settings-audio-controls` reads only `audio-auto-sensitivity-text`.
- **minor 12** `gpui-client/docs/audit2-c.md:143` (C-13): the commit replaced the row's "**Measured (fix2, not
  changed):** …typing 265–293 of 300 frames, a door 298, … a −40 dBFS fan … 300 of 300…" record with the outcome
  instead of adding the outcome beside it; the measured evidence is gone from the audit row (it is still printed by
  `without_noise_suppression_the_floor_stays_below_speech`).

### (e) Tests
`the_auto_sensitivity_text_follows_noise_suppression`: Studio for 0/1/2, Off for 0, default for 1 and 2.
`settings-audio-controls` extended: NS Off by its segment → Off text; Standard → default text; placed before the
mic test starts, NS restored, so later steps are unaffected. Core tests unchanged in behaviour.

### (f) Documents
FEATURES 7.5 and 9.5, PARITY 7.5 (partial → needs owner, b4 / c11), HANDOFF a7, audit C-42: true. C-13: minor 12.

### (g) Scope
Clean apart from minor 12. Nothing heard changes.

---

## a22 T-9. Your own name on its own line in voice (`882855db`)

### (a) Verdict
**Built as decided** (one document from the note's list missing, minor 13).

### (b) Rules
| Rule | Status | Where |
|---|---|---|
| In a session (`in_session`: channel or DM call) identity on a full-width row, then the four buttons in today's order | met | `user_panel.rs:780-788`, `:682-743` |
| 8 px between (`mb_2`), 32 px button row, `justify_between` | met | `:784`, `:683` |
| Outside a session unchanged | met | `:786` is the old row; `controls` style unchanged in that branch |
| Bubble stays a child of the `.relative()` mute button | met | `:725-727` |
| No hard-coded height; the measured height carries it | met | measuring canvas unchanged, `:759-775` |
| Probe `user-panel-name` on the name column | met | `:635-641` |
| Optional `mr(-4)` for a symmetric hover | taken | `:663` |

### (c) Open points
1. DM calls too (`in_session`). Taken. 2. `justify_between`. Taken. 3. FEATURES 7.1. Taken.

### (d) Findings
- **minor 13** the note's Documents asked for a before / after strip in `gpui-client/docs/captures/fixes/` (as
  T-1 to T-5 have, `captures.md:114-118`): there is no `T-9.jpg` and no line in `captures.md`; HANDOFF c1 doesn't
  mention the two-row panel either.

### (e) Tests
`theme_screens.rs` T-9 arm: the nine in-session screens assert the mute button below the name column and the
column ≥ 120 px; `main-home`, `dm-plain`, `profile-popup` assert one row; `image-viewer` excluded (no user panel).
Probes are cleared per screen (`forget_all`, `theme_screens.rs:74`) and a missing probe panics, so no stale or
vacuous pass. `voice-join` checks two rows in voice and one after leaving; both waits can't match the earlier
layout's stale probe values. No existing assertion changed.

### (f) Documents
FEATURES 7.1, PARITY 9.3, HANDOFF a22 T-9, audit2-themes T-9: true. Minor 13.

### (g) Scope
Clean.

### (h) Unconfirmed
The note's trap: self-tests that click sidebar rows near the bottom while in voice (e.g. `voice-member-drag`, joins
at 800 × 600) now have 40 px more panel over the list; only a run of the voice self-tests confirms them.

---

## Outside the changes (observations, not counted)
- `people.rs:142-152` with `layout.rs:340-343`: when at least one person tile exists but every visible person is
  pinned (e.g. C=4, S=2, P=3: the one person tile is us), a hidden speaker gets `Wait(3 s)` again and again for as
  long as they talk: a re-check timer while nothing can change. Pre-existing (same counts before a2); a2 removed
  only the 0-slot case, as the note asked.
