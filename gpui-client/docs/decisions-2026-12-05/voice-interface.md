# Implementation notes: the voice interface (the owner's decisions of 2026-12-05)

Decisions a2, a3, a4, a5, a7 and a22's T-9 of `gpui-client/HANDOFF.md` §6 (a). Read at head `0836a57e`
(branch `gpui-client`). Every path is from the repository root. Nothing here was built or run: where a number
comes from reading the code rather than from a measurement, the text says so.

None of the six changes what is heard (each section's Traps says why).

---

## a2. The voice grid reserves tiles

**Decided.** `gpui-client/HANDOFF.md:1742-1743` (audit 2 C-1, FEATURES 7.3): "always one tile for people, carrying
the "+N more" count, and one "+N streams" tile for the streams that don't fit, so nothing in the channel is
missing from the grid."

**Today.**

- `gpui-client/crates/decibell-voice/src/layout.rs:121-145` (`stage`) lays the grid out. The capacity `cap` is
  `grid_capacity` (`layout.rs:80-86`): how many columns of tiles at least 200 px wide (`MIN_TILE_W`, `:16`) and
  rows at least 112.5 px high fit, with 12 px gaps, never less than 1. Then streams take slots first:
  `stream_slots = streams.min(cap)` (`:129`), `people_cap = cap - stream_slots` (`:130`), the "+N more" flag
  only while `people_cap > 0` (`:131`), `slots = people_cap - 1` when people overflow (`:132`), and the grid is
  fitted to `stream_slots + slots + flag` tiles (`:133-134`).
- When streams fill the capacity, `people_cap` is 0: the fit counts streams only. Streams past the capacity
  get no tile: the pane takes only `stage.stream_slots` of them (`gpui-client/crates/decibell-voice/src/pane.rs:237`,
  `:241`) and drops every other stream tile (`:262`), with its `Viewer` (the decoder; `tiles.rs:280-281`, `:311`),
  even for a watched stream.
- The people: `People::place` (`gpui-client/crates/decibell-voice/src/people.rs:79-134`, called at `pane.rs:208`)
  asks `Visible::reconcile` (`layout.rs:185-213`) for `slots` people. With 0 slots it returns nobody, pinned
  people too (`next.truncate(slots)` at `layout.rs:210`), ourselves included. But `People::place` builds the
  "+N more" tile whenever `slots < roster.len()` (`people.rs:82-83`, `:115-129`), so with 0 slots that tile
  exists, listing everyone, and `grid_rows` draws it (`pane.rs:514-516`). The layout didn't count it
  (`layout.rs:131`, `:133`), so it lands outside the fitted grid: in an empty slot of the last row, or in an
  extra row below the stage's box (the stage scrolls). This is from reading the code, not from a run. The audit
  and the `voice-grid` self-test follow `layout.rs`'s flag (`selftests/grid.rs:92-96`), and the test notes the
  case isn't reached (`selftests/grid.rs:12`).
- Pinned people are us and every streamer (`pane.rs:170-174`). When the pinned people outnumber the person
  slots, `truncate` (`layout.rs:210`) keeps whoever comes first (the previous layout's people, then pinned people
  in roster order). That isn't always us.
- The swap timer: with no person tile, `Visible::check` (`layout.rs:254-289`) finds a hidden speaker but no
  victim and returns `Wait(SWAP_COOLDOWN)` (`:282-285`). `People::check` (`people.rs:142-152`) then schedules a
  3 s re-check that repeats for as long as a hidden person talks.
- **The smallest window, 800 × 600.** Worked out from the code, not measured. The stage's height is 600 − 32 (title
  bar, `gpui-client/crates/decibell-ui/src/titlebar.rs:14`) − 64 (server bar,
  `gpui-client/crates/decibell-shell/src/server_bar.rs:80`) − 8 (gutter `pb_2`,
  `gpui-client/crates/decibell-shell/src/main_view.rs:262`) − 2 (the workspace's border, `main_view.rs:165`) − 48
  (voice header `h_12`, `pane.rs:466`) − 24 − 96 (stage padding, `pane.rs:40-42`, `:333`) = **326 px**. Its width
  is 800 − 16 (`px_2`, `main_view.rs:262`) − 2 − 240 (default sidebar,
  `gpui-client/crates/decibell-model/src/stores/layout.rs:22`) − 48 (`pane.rs:332`) = **494 px**.
  `grid_capacity(494, 326)` gives 2 columns × 2 rows = **4 tiles**. The sidebar can be 180 to 480 px
  (`stores/layout.rs:20-21`). With the sidebar wider than about 322 px only one column fits: **capacity 2**. The
  reconnecting banner (32 px, `main_view.rs:209`) and the crash-report banner (36 px, `main_view.rs:275`)
  still leave 2 rows. `voice-grid` logs the stage as drawn (`selftests/grid.rs:148-155`), so it can confirm these
  numbers.

**Change.** In what follows, P is the number of people in the session (us included), S the number of live
streams, and C the capacity as computed today (`grid_capacity`, unchanged). The grid mode applies whenever
S > 0 or P > 1, as today. Otherwise the alone stage shows, unchanged.

1. **A floor for small stages.** C′ = max(C, [P > 0] + [S > 0]): when people and streams are both present, each
   kind gets a tile even where the stage holds only one. The tiles then shrink below the 200 px floor;
   `fit_grid` already allows that.
2. **People's reserve.** R = 1 if P > 0, else 0. The streams may use C′ − R slots ("stream room").
3. **Streams.** If S ≤ stream room: S stream tiles and no "+N streams" tile. Otherwise: (stream room − 1)
   stream tiles and a "+N streams" tile with N = S − (stream room − 1). With a stream room of 1 there is no
   stream tile, only "+S streams".
4. **People.** People room = C′ − stream tiles − [the "+N streams" tile is there]. It is always ≥ R. If
   P ≤ people room: P person tiles and no "+N more". Otherwise: (people room − 1) person tiles and "+N more"
   with N = P − (people room − 1). With a people room of 1 and P ≥ 2, there is no person tile: the one people
   tile is "+P more", which lists everyone, us included. That is how the tile "carries the +N more count".
5. **Order and size.** In reading order: the stream tiles, "+N streams", the person tiles, then "+N more". All
   tiles are equal 16:9, and `fit_grid` is given the total.
6. **Which streams keep a tile** when they don't all fit: watched streams first (so they keep their tile and
   decoder), then the rest in the server's order (`StreamsStore::session`,
   `gpui-client/crates/decibell-model/src/live/voice/streams.rs:98-109`). The tiles are drawn in the server's
   order. The hidden streams are listed in the server's order.
7. **Which people keep a tile.** Today's rules (`layout.rs:147-153`, spec
   `docs/superpowers/specs/2026-10-04-voice-view-redesign.md:45-51`) stay. Us and every streamer are pinned.
   The rest fill in roster order, and when there are too many, the unpinned person quiet longest goes first. A
   hidden speaker who talks for 0.6 s takes the place of the visible, unpinned, silent person quiet longest, at
   most one swap per 3 s. **New:** when the pinned people alone outnumber the person tiles, our own tile is kept
   first, then streamers in roster order. With no person tile at all there is no swap and no timer. "+N more"
   outlines green while anyone in it talks, as it does today (`tiles.rs:757`, `:778-784`).
8. **The "+N streams" tile.** It has the same frame and size as "+N more" (`tiles.rs:794-811`: `bg_light`, 1 px
   border, `radius_lg`, raised shadow). Inside: up to three stacked avatars of the hidden streamers, then "+N"
   and "streams" ("stream" when N = 1). Its tooltip is "N more streams in <channel>". Counts go through
   `decibell_model::regional::Regional::get().group(..)`, as `tiles.rs:814`, `:842` do.
   - It is a tab stop. A click, Enter or Space toggles a list above it, as "+N more" does (`tiles.rs:761-773`,
     `:815-832`: `Popover`, `prefer(Side::Above)`, and the press that dismissed the list doesn't reopen it). The
     list's heading is "N STREAMS IN <CHANNEL>".
   - One row per hidden stream: the streamer's avatar, then "<nickname>'s screen" or "Your screen". After the
     name come the quality as plain text (resolution · fps · codec, from the same `StreamInfo` fields as
     `scrim::quality_pill`, `scrim.rs:169`) and "Watching" when we watch it.
   - A click on a row does what a click on that stream's tile does (`tiles.rs:641-653`): if the stream is
     watched, is our own, or nothing else is watched, `actions::voice::focus_stream`; otherwise
     `actions::voice::switch_to_stream`.
   - A row that isn't watched gets a "Watch too" button while another stream is watched
     (`actions::voice::watch_stream_too`), as the tile's hover offers.
   - A stream this machine can't decode is dimmed, reads "Can't play <codec>" and takes no click
     (`codecs::can_watch`, as at `pane.rs:250`).
   - A right click on a watched row opens the stream menu (`crate::state::open_stream_menu`, `state.rs:213`).
   - Any action closes the list. Focusing a stream covers the stage, so a stream can be watched without having
     a tile.
   - The tile and the list hold no `Viewer` and no thumbnail.
9. **Worked cases (C from the 800 × 600 arithmetic above).**

   | Window | S | P | The grid |
   |---|---|---|---|
   | 800 × 600, default sidebar (C = 4) | 2 | 3 | 2 streams, 1 person, "+2 more" (as today) |
   | 800 × 600, default sidebar (C = 4) | 3 | 3 | 3 streams, "+3 more" |
   | 800 × 600, default sidebar (C = 4) | 4 | 4 | 2 streams, "+2 streams", "+4 more" |
   | 800 × 600, default sidebar (C = 4) | 0 | 6 | 3 people, "+3 more" (as today) |
   | 800 × 600, sidebar at 480 px (C = 2, one column) | 2 | 3 | "+2 streams", "+3 more" |
   | 800 × 600, sidebar at 480 px (C = 2, one column) | 1 | 3 | 1 stream, "+3 more" |

**Where and how.**

1. `layout.rs:109-119` (`Stage`): add `pub streams_more: usize` (the N of "+N streams"; 0 means no tile) and
   `pub people_more: bool`. Keep `stream_slots` (the stream tiles) and `slots` (the person tiles) as they are,
   and update the doc comment.
2. `layout.rs:127-139` (the grid branch of `stage`): replace the arithmetic.
   ```rust
   let reserve = usize::from(people > 0);
   let cap = grid_capacity(width, height, TILE_GAP, MIN_TILE_W).max(reserve + usize::from(streams > 0));
   let room = cap - reserve;
   let (stream_slots, streams_more) = if streams <= room { (streams, 0) } else { (room - 1, streams - (room - 1)) };
   let people_room = cap - stream_slots - usize::from(streams_more > 0);
   let people_more = people > people_room;
   let slots = if people_more { people_room - 1 } else { people };
   let total = (stream_slots + usize::from(streams_more > 0) + slots + usize::from(people_more)).max(1);
   ```
   With no streams this is exactly today's people arithmetic.
3. `layout.rs`: add a pure function
   `pub fn split_streams(order: &[Uid], tiles: usize, keep: &HashSet<Uid>) -> (Vec<Uid>, Vec<Uid>)`. It picks
   `keep` (the watched owners) first, then the rest in `order`, up to `tiles`. It returns the chosen ones and the
   others, each in `order`.
4. `layout.rs:185` (`Visible::reconcile`): add a parameter `first: Option<Uid>` (us). Just before the `truncate`
   at `:210`, if `next.len() > slots`, `slots > 0`, and `first` sits at an index ≥ `slots`, swap it into
   `slots - 1`. People in place stay in place; only the tile that was being cut changes.
5. `layout.rs:255` (`Visible::check`): return `Check::Idle` when `slots == 0` (there is no tile to swap into).
   This removes the 3 s re-check described above.
6. `people.rs:81` (`People::place`): pass `Some(tcx.me)` to `reconcile`. Nothing else changes there: its
   overflow test (`slots < roster.len()`, `:82`) is the same as the new `stage.people_more`.
7. `gpui-client/crates/decibell-voice/src/tiles.rs`: beside `OverflowData` / `OverflowTile` (`:670-853`) and
   `overflow_list` (`:855-959`), add `StreamOverflowData` and `StreamOverflowTile`.
   - Fields: `width`, `server`, `channel_name`, and one row per hidden stream with `info: StreamInfo`,
     `watching`, `own`, `watching_others`, `blocked: Option<SharedString>`, all computed by the pane as
     `StreamData` is (`pane.rs:244-253`).
   - `set()` notifies only when something besides the width changed (the pattern at `tiles.rs:723-735`).
   - Watch the hidden streamers' names (`Watch::people`, as at `tiles.rs:706`) and nothing else.
   - Names go through `display_name(server, uid, &user_name(..), cx)`, the server nickname rule.
   - Probes: `streams-overflow-tile` on the tile, the flag `streams-overflow-list` while the list is open, and
     `hidden-stream-row:<uid>` on each row.
8. `pane.rs`:
   - Fields and setup: add `stream_overflow: Option<Entity<StreamOverflowTile>>` to `VoicePane` (`:61-80`, set
     up at `:116-150`) and `hidden_streams: Vec<Uid>` to `Shown` (`:46-59`), so a change redraws.
   - Choosing the stream tiles: in `relayout`, after the stage (`:193`), compute `keep` from
     `watching.list()`, `order` from `streams`, and
     `let (visible_streams, hidden_streams) = layout::split_streams(&order, stage.stream_slots, &keep)`.
   - Replace the two `.take(stage.stream_slots)` at `:237` and `:241` with a filter on `visible_streams`.
   - The "+N streams" tile: after the stream tiles, clear `stream_overflow` while a stream is focused (as
     `:239` clears the tiles). Otherwise create or update it when `hidden_streams` isn't empty, and drop it when
     it is.
   - Drawing: in `grid_rows` (`:499-518`), push it, cached at the tile size, right after the stream tiles
     (`:502-507`).
   - Update the module doc (`:1-13`).
9. `gpui-client/crates/decibell-voice/src/selftests/grid.rs`:
   - `Kind` (`:29-34`): add `MoreStreams` between `Stream` and `Person`. The reading-order check sorts by the
     discriminant (`:106-111`).
   - `drawn` (`:50-56`): add the key `streams-overflow-tile`.
   - `check` (`:85-104`): read `want.streams_more` and `want.people_more` instead of recomputing `more`, and
     count the new kind.
   - Remove the note at `:12`.

**Tests.**

- **Existing, still to pass.** Unit tests in `layout.rs`: `fit_grid_prefers_the_widest_tile`, `capacities`,
  `stage_modes` (each of its asserts holds under the new rule: `stage(3, 2, 512., 336.)` is still 2 streams and 1
  person; `stage(25, 0, 900., 400.)` is still 11 people), `reconcile_keeps_pinned_and_drops_the_latest_joiner`
  and `a_hidden_speaker_swaps_in_after_talking_and_the_cooldown` (pass `None` for `first`), and
  `no_victim_when_everyone_visible_is_pinned_or_talking` (slots 2: still `Wait`). Self-tests: `voice-grid`,
  `voice-two-streams` (`selftests.rs:1996-2006`: "+N more" at 800 × 600 with 2 streams and 3 people, unchanged),
  `voice-focus-view`, `voice-watch`.
- **New unit tests in `layout.rs`.**
  - `a_tile_is_always_kept_for_people`: `stage(3, 3, 512., 336.)` (C = 4) gives stream tiles 3, `streams_more` 0,
    person tiles 0, `people_more` true. `stage(4, 4, 512., 336.)` gives 2, 2, 0, true.
  - `streams_past_the_grid_go_into_plus_n_streams`: `stage(9, 6, 512., 336.)` gives 2, 4, 0, true, total 4.
  - `the_smallest_stage_has_both_kinds`: in a box where `grid_capacity` is 1 (e.g. 150 × 80), `stage(2, 1, ..)`
    gives 1 stream tile and "+2 more".
  - `at_800_by_600`: `stage(3, 2, 494., 326.)` gives (2, 0, 1, true) with 2 columns. `stage(3, 2, 254., 326.)`
    gives (0, 2, 0, true) with 1 column.
  - `split_streams_keeps_watched_streams_first`: order `[1, 2, 3, 4]`, 2 tiles, keep `{4}` gives `([1, 4], [2, 3])`.
  - `reconcile_keeps_us_when_pinned_people_overflow`: pinned `{2, 3, 4}`, us 3, 1 slot gives `[3]`.
  - `no_swap_without_a_person_tile`: `check` with 0 slots and a hidden speaker past 600 ms returns `Idle`.
- **`voice-grid`, new case "streams fill the grid".**
  1. At 800 × 600, set the sidebar to 480 px (`model.layout.update(cx, |l, cx| l.set_sidebar_width(480., cx))`,
     `stores/layout.rs:226`). The drawn grid is "+2 streams" then "+3 more", one column.
  2. Click "+2 streams": the `streams-overflow-list` flag comes up.
  3. Click perf4's row: `watching.focused == perf4`.
  4. Back to the grid (Escape), then put the sidebar back to 240.
- **By eye.** Owner's c1 (HANDOFF §6 (c)) for the look of the new tile and its list.

**Documents.**

- **`docs/FEATURES.md:128` (Voice view).** Replace "Streams take the slots first: … (the "+N more" tile counts
  people only)." with: "Streams come first, but one tile is always kept for people: when the people don't all
  fit, their last tile is "+N more" (with a single tile left for people, it lists everyone, you included), and
  when the streams don't fit in the rest, their last tile is "+N streams", whose list offers each hidden stream's
  Watch / Switch / Watch too / Preview as its tile would. Watched streams keep their tiles first. Nothing in the
  channel is missing from the grid. At 800 × 600 with the default sidebar the stage holds 2 × 2 tiles." Add
  `people.rs` to the row's paths.
- **`gpui-client/PARITY.md:138` (7.3).** Drop the "Missing … a2" sentence. Add the new unit tests and
  `voice-grid`'s new case.
- **`gpui-client/HANDOFF.md:1742-1743` (a2).** Mark it built with the commit. Its look stays in c1.
- **`gpui-client/docs/audit2-c.md:103` (C-1).** Outcome: decided a2 and built.

**Traps.**

- **A watched stream that loses its tile loses only its tile.** Its `Viewer`, and so its decoding, goes with the
  tile (`tiles.rs:280-281`), but the watch and the stream's sound must not be touched: never call
  `stop_watching` from the layout. The list shows it as "Watching".
- **Resources.**
  - No timer: the `slots == 0` fix removes one.
  - No polling.
  - The new tile has no animation and notifies only on change.
  - Hidden streams get no viewer and no thumbnail subscription.
  - `relayout` still runs only on store changes and size changes (`pane.rs:97-106`, `:310-315`), never in
    `render`.
- **Keep the counts derived once.** `stage.streams_more` must equal `hidden_streams.len()`, and `People`'s
  overflow must equal `stage.people_more`. The self-test must read `layout::stage`, not recompute the rule (it
  recomputes today, `grid.rs:94-96`).
- **Don't rely on S ≤ P** (a streamer is normally in the channel, but stores update one at a time). The rules
  above hold for any S and P.
- **Each grid tile is a cached view sized at the tile** (`pane.rs:506-516`). Cache the new one the same way, or
  it is laid out at the wrong size.
- **Counts and nicknames.** Counts go through `Regional`, names through `display_name` (CLAUDE.md).
- **What is heard.** Nothing: the layout never touches audio.

**Open points.**

1. **With one people tile and two or more people**, I read "carrying the +N more count" as: that tile is
   "+P more" and lists everyone, us included (today's overflow tile, no new design). The alternative is to keep
   one person (us, or the latest speaker) with the count folded into the tile, which needs a new tile design.
   *Recommend the first.*
2. **Pinned people beyond the person tiles.** *Recommend:* us first, then streamers in roster order. Today the cut
   is arbitrary.
3. **Which streams keep tiles.** *Recommend:* watched first, then the server's order. Our own stream isn't
   pinned (it is one click away in the list).
4. **The "+N streams" list.** Its rows and actions are as in Change item 8. *Recommend* the same look as
   "+N more", with no outline for watched hidden streams beyond the accent outline while the list is open.
5. **A stage that holds one tile** (below 800 × 600, e.g. X11's smaller minimum, HANDOFF §5). *Recommend* the
   floor of two tiles (rule 1).

**Size.** Medium. The layout rule is a few lines; the "+N streams" tile with its list and the self-test case are
most of the work.

---

## a3. Studio Mode's dimmed switches become inert

**Decided.** `gpui-client/HANDOFF.md:1744-1745` (C-25's second half, D-18): "Echo Cancellation, Noise Suppression
and Automatic Gain Control take no clicks while Studio Mode is on, like the auto-sensitivity switch."

**Today.**

- **The controls.** Settings → Audio → Voice Processing
  (`gpui-client/crates/decibell-settings/src/tabs/audio.rs:1036-1079`) draws the three controls in one group,
  dimmed to 45 % in Studio Mode (`.when(studio, |this| this.opacity(0.45))`, `:1066`):
  - Echo Cancellation: a `ToggleRow` whose toggle calls `actions::voice::set_aec_enabled(!s.aec)` (`:1068-1070`).
  - Noise Suppression: `noise_suppression_card(s.ns, cx)` (`:1072`, defined at `:516-556`), a `SegmentedControl`
    whose `on_change` calls `actions::voice::set_noise_suppression_level` (`:553`).
  - Automatic Gain Control: a `ToggleRow` that calls `actions::voice::set_agc_enabled(!s.agc)` (`:1074-1076`).

  `studio` is the saved setting `s.studio_mode` (`:999`).
- **What a click does.** Each action saves the setting and sends it to the engine
  (`gpui-client/crates/decibell-model/src/actions/voice.rs:910-930`). In Studio Mode the engine's stereo path
  bypasses all three. The core still applies the message to its mono chain (`crates/decibell-core/src/media/pipeline.rs:1024-1048`)
  and doesn't restart the echo loopback in Studio Mode (`:1028`), so the change takes effect when Studio Mode
  ends.
- **The mic test.** A running mic test restarts on any of these changes: the settings observer compares
  `Shown::processing`, which includes them (`audio.rs:175-190`, `:77-95`).
- **How the auto-sensitivity switch was made inert** (commit `e70d866f`):
  - `auto_sensitivity_toggled(studio, saved) -> Option<bool>` (`audio.rs:396-402`) returns `None` in Studio Mode,
    and the switch's `on_toggle` calls the action only on `Some` (`:1026-1030`).
  - The switch draws the forced state `auto_sens && !studio` (`:1023`) inside a row dimmed to 45 % (`:1014`).
  - It stays a tab stop with a pointer cursor: only the handler does nothing.
  - Unit test `the_auto_sensitivity_switch_changes_nothing_in_studio_mode` (`:1169-1176`). Self-test
    `voice-studio` clicks it twice and checks the saved value
    (`gpui-client/crates/decibell-voice/src/selftests/studio.rs:270-287`).
- **Every place the three can change.** In the interface, only these three controls in Settings → Audio.
  - Not in the dock (`dock.rs`), the menus (`menus.rs`) or the user panel: a search for
    `set_aec_enabled|set_agc_enabled|set_noise_suppression_level` in `gpui-client/crates` finds no other caller in
    the client.
  - Not by hotkey: the hotkey actions are mute, deafen, push to talk, push to mute, leave, answer, decline
    (`crates/decibell-core/src/hotkeys/mod.rs:58-68`), which is also all `decibell --hotkey` takes.
  - Other callers, not user clicks: the engine prefs re-sent to a new engine (`actions/voice.rs:412-426`,
    `:434-438`: the saved values, not a change); the headless test peer's `AudioRaw` / `TalkInput` steps
    (`gpui-client/crates/decibell-model/src/bin/headless/live.rs:417-431`); self-tests (e.g.
    `decibell-settings/src/selftests/clipping.rs:232`).

**Change.**

- While Studio Mode is on (the saved `studio_mode`, the same flag that dims the group), none of these changes
  anything: a click, Enter or Space on the Echo Cancellation switch, the Automatic Gain Control switch, or any
  Noise Suppression segment. Nothing is saved, nothing is sent to the engine, and the drawn state stays the saved
  value.
- The drawing doesn't change: 45 %, saved values shown.
- With Studio Mode off, all three work as today. The values saved before Studio Mode apply again when it ends.

**Where and how.**

1. `audio.rs`, beside `auto_sensitivity_toggled` (`:396-402`): add a pure helper with a doc comment in the same
   words: `fn processing_change<T>(studio: bool, next: T) -> Option<T> { (!studio).then_some(next) }`.
2. `audio.rs:1070` and `:1076`: route both switches through the helper, e.g.
   `.on_toggle(move |_, _, cx| if let Some(on) = processing_change(studio, !s.aec) { actions::voice::set_aec_enabled(on, cx) })`,
   and the same with `s.agc` / `set_agc_enabled`.
3. `audio.rs:516` (`noise_suppression_card`): add a `studio: bool` parameter. In `on_change` (`:553`), call
   `set_noise_suppression_level` only on `processing_change(studio, next.level())`. Pass `studio` at `:1072`.
4. Update the comment at `:1001-1002`. The probe `audio-processing-drawn` stays as it is.
5. Leave `actions::voice::set_*` in `decibell-model` unguarded: the headless peer, the self-tests and the engine
   prefs call them, and the decision is about clicks.

**Tests.**

- **Existing.** `the_auto_sensitivity_switch_changes_nothing_in_studio_mode`, and `voice-studio` (still passes),
  `settings-audio-controls`, `voice-processing`.
- **New unit test in `audio.rs`'s tests:** `the_processing_controls_change_nothing_in_studio_mode` (the helper:
  `None` in Studio Mode for a bool and for a level, `Some` otherwise).
- **`voice-studio`, extended.** After the auto-sensitivity clicks (`selftests/studio.rs:276-287`), click the
  `audio-aec` switch, the `audio-agc` switch, and the Noise Suppression segments `audio-ns:0` and `audio-ns:2`.
  Those keys come from `SegmentedControl::probe`, which writes `<key>:<index>`
  (`gpui-client/crates/decibell-ui/src/toggles.rs:356`). Then assert that `aec_enabled`,
  `noise_suppression_level` and `agc_enabled` are what they were before the clicks. Update the test's `about`
  (`STUDIO_ABOUT`, `:31`).
- **No sample-exact test.** Nothing heard changes (Traps).

**Documents.**

- **`docs/FEATURES.md:137` (Music / Studio Mode).** Replace "the processing controls and the auto-sensitivity
  switch are drawn dimmed (that switch reads off, and a click on it changes nothing: …)" with "Echo Cancellation,
  Noise Suppression, Automatic Gain Control and the auto-sensitivity switch are drawn dimmed and take no clicks
  (the auto-sensitivity switch reads off; each saved choice applies again when Studio Mode ends)".
- **`docs/FEATURES.md:167` (Settings → Audio).** One clause: "in Studio Mode the three processing controls and the
  automatic switch are dimmed and take no clicks".
- **`gpui-client/PARITY.md:147` (7.12) and `:177` (9.5).** Drop "Missing … a3" and add the new test.
- **`gpui-client/HANDOFF.md:1744-1745`.** Built.
- **Audit outcomes.** `gpui-client/docs/audit2-c.md:219` (C-25) and `gpui-client/docs/audit2-d.md:238` (D-18).

**Traps.**

- **The audio rule.** This changes nothing that is produced in any state. It stops three settings changing while
  they are bypassed, and as a side effect removes a mic-test restart (stopping and reopening the test's
  microphone) that such a click caused (`audio.rs:181-187`). That is a removed interruption, not a new one.
- **Don't use `.disabled(studio)` without thinking.**
  - `Switch::disabled` dims the switch to 50 % itself (`decibell-ui/src/toggles.rs:101-104`), on top of the
    group's 45 %. `ToggleRow::disabled` also mutes the title colour (`decibell-settings/src/rows.rs:84`). The
    three would then look dimmer than the auto-sensitivity switch.
  - A control's tab-stop flag is fixed the first time it is drawn (`decibell-ui/src/interaction.rs:10-20`:
    `use_keyed_state` runs its initialiser once). So a tab opened before Studio Mode keeps disabled switches in
    the tab order anyway.
- **The C-23 corner.** When the stereo encoder can't be made, the setting is on but the engine runs mono with
  processing (`pipeline.rs:1053-1057`; FEATURES 7.12). The three are then real but inert until the setting goes
  off. Open point 2.

**Open points.**

1. **A real disabled state** (not-allowed cursor, out of the tab order) instead of inert handlers. *Recommend*
   inert handlers now, exactly like the auto-sensitivity switch. If he wants the cursor and tab order changed,
   change all four together.
2. **Key inertness on the engine** (`session.studio_active`) rather than the setting, for C-23. *Recommend* the
   setting: it is what the dimming uses, and the case is rare.
3. **Text saying why** (e.g. a tooltip "Bypassed in Music / Studio Mode" on the group). *Recommend* none: the
   Studio Mode switch's description is just above.

**Size.** Small: three handlers and a helper, one unit test, one self-test step.

---

## a4. No "You're muted" bubble in fullscreen without Speak

**Decided.** `gpui-client/HANDOFF.md:1746-1747` (C-35 / D-6): "the fullscreen stream bar follows the user panel's
rule."

**Today.**

- **The user panel.** `gpui-client/crates/decibell-shell/src/user_panel.rs:287-291`: `speak_blocked` is true in a
  connected channel where `model.channel_permission(server, channel, perm::SPEAK)` is false
  (`gpui-client/crates/decibell-model/src/lib.rs:266-273`). The bubble shows only for
  `muted_speaking && !speak_blocked`, and the probe flags are at `:293-294`. The bubble is drawn at `:705-707`.
- **The fullscreen bar.** `gpui-client/crates/decibell-voice/src/focus.rs:513-516` reads `muted_speaking`, and
  `:783-785` draws `decibell_shell::muted_speech_bubble("fs-muted-speaking", cx)` whenever
  `muted_speaking && t > 0.`, with no Speak check.
- **The self-test.** `voice-fullscreen-bubble` asserts today's behaviour and fails if it changes
  (`gpui-client/crates/decibell-voice/src/selftests/gates.rs:262-272`, its `about` at `:37`).
- **FEATURES.** `docs/FEATURES.md:139` records the difference.

**Change.**

- The fullscreen bar draws the bubble only when `muted_speaking && !speak_blocked`, with `speak_blocked`
  computed exactly as the user panel computes it.
- In a DM call (no channel) nothing changes. Nothing else on the bar changes either (see open point 1).

**Where and how.**

1. **`user_panel.rs`: one rule for both places.**
   - Move the computation at `:287-289` into `pub fn speak_blocked(model: &Model, cx: &App) -> bool`. It reads
     `model.live.voice.session.read(cx).connected()`, then `channel_permission(.., perm::SPEAK, ..)`.
   - Add `pub fn shows_muted_bubble(muted_speaking: bool, speak_blocked: bool) -> bool { muted_speaking && !speak_blocked }`.
   - Use both in `UserPanel::render` (`:288-291`), with the same result as today.
   - Export them beside `muted_speech_bubble` (`gpui-client/crates/decibell-shell/src/lib.rs:59`).
2. **`focus.rs`: the bar.**
   - In `FocusView::render`, after `:516`, compute `let speak_blocked = decibell_shell::speak_blocked(&model, cx);`.
   - At `:783` use `decibell_shell::shows_muted_bubble(muted_speaking, speak_blocked) && t > 0.`.
   - Record a flag for the tests: `decibell_shell::probes::flag("fs-muted-speaking-shown", ..)`.
3. **Redrawing.** `FocusView` redraws on session changes (`focus.rs:95`). The bubble only ever appears with a
   session notification (`muted_speaking` flips), so the permission is read at that moment. If Speak is taken
   away while the bubble is up, it stays until it goes (at most 3 s), as in the panel. No new observer is
   needed.

**Tests.**

- **New unit test in `decibell-shell`:** `the_muted_bubble_needs_speak` (the pure rule).
  `gpui-client/crates/decibell-shell/src/user_panel.rs` has no test module yet, so add one.
- **`voice-fullscreen-bubble`, step 1 (`gates.rs:262-272`).** Turn it around. While the tone plays without
  Speak, poll for 2.8 s as `voice-no-speak` does (`gates.rs:154-158`) and assert that neither
  `fs-muted-speaking-shown` nor `user-panel-muted-speaking` is ever set. Update the `about` (`:37`) and the log
  line (`:267-271`). Steps 2 and 3 (Speak given back: the bubble over the bar's mute button; a click unmutes once)
  are unchanged.
- **Unchanged and still to pass:** `voice-no-speak`, `voice-muted-bubble`, `voice-fullscreen-bar`.

**Documents.**

- **`docs/FEATURES.md:139` ("You're muted").** The last sentence becomes "Neither the user panel nor the
  fullscreen bar shows it in a channel where you lack Speak (unmuting wouldn't let you talk)."
- **`docs/FEATURES.md:151` (Watching).** "mute (with the "You're muted" bubble)" becomes "mute (with the "You're
  muted" bubble, not where you lack Speak)".
- **`gpui-client/PARITY.md:149` (7.14) and `:161` (8.4).** Drop "Missing … a4" and describe the new step 1.
- **`gpui-client/HANDOFF.md:1746-1747`.** Built.
- **Audit records.** `gpui-client/docs/audit2-c.md:248` (C-35) and `gpui-client/docs/audit2-d.md:128` (D-6). The
  L-14 note at `gpui-client/docs/audit2-verify.md:258-262` says the test "fails if it changes": record that it
  was changed by a4.

**Traps.**

- **What is heard.** Nothing: the core's detector is untouched.
- **Don't duplicate the permission logic.** One function, two callers, or the two places drift again (that was
  C-35).
- **`channel_permission` returns false while the community isn't loaded** (`lib.rs:267-269`). The panel already
  treats that as blocked, and the bar now does the same.

**Open points.**

1. **The bar's mute button and the dock's** don't show the blocked state the panel shows (the panel shows the
   muted icon and the tooltip "You can't speak in this channel", `user_panel.rs:690-697`; the bar's is at
   `focus.rs:774-782`). *Recommend* leaving them: not decided. Ask him if he wants them to match.

**Size.** Small: one shared function, one condition, one self-test step.

---

## a5. Clipping: the counting stays, the text is corrected

**Decided.** `gpui-client/HANDOFF.md:1748-1750` (C-37): "Raw full-scale samples keep counting (the converter
clipped). The badge's tooltip and FEATURES 7.15 say so, and advise lowering the microphone's level in the system
or moving back when Input Volume isn't the cause."

**Today.**

- **The detector.** `crates/decibell-core/src/media/capture_chain.rs:1189-1240` (`ClipDetector`) inspects each
  raw 20 ms frame before processing. A sample counts when `|s| ≥ 32_700`, or when
  `|s| / 32768 × max(Input Volume, 1.0) ≥ 0.995` (`:1219-1231`). Three counted samples in a frame turn
  clipping on, held for 75 frames, 1.5 s (`:1197-1200`).
- **What that means.** Because the gain is taken as at least 1.0:
  - At Input Volume ≤ 100 % a sample counts from |s| ≥ 32,605 (99.5 % of full scale, −0.04 dBFS) as the
    microphone delivered it. Lowering Input Volume can't clear the badge.
  - Above 100 %, a sample counts when it reaches 99.5 % after Input Volume. That includes samples that were
    already clipped on arrival.
- **Where it runs.** The callers are voice (`crates/decibell-core/src/media/pipeline.rs:1321-1322`, 960 samples per
  frame), Studio Mode (`pipeline.rs:1198-1199`, 1,920 interleaved samples) and the mic test
  (`crates/decibell-core/src/media/mic_test.rs:284-285`). Nothing is counted while muted (`pipeline.rs:1323-1324`,
  `:1200-1201`).
- **What reaches the client.** One bool: `VoiceEvent::InputLevel(rms_db, mic_clipping)` (`pipeline.rs:1232`,
  `:1371`) feeds the model's `InputLevel::set_sample`
  (`gpui-client/crates/decibell-model/src/live/voice/speaking.rs:88-91`, from `events/voice.rs:94`). The mic test
  publishes `MIC_CLIPPING`, which the tab reads (`audio.rs:356`).
- **The badge.** `gpui-client/crates/decibell-settings/src/tabs/audio.rs:727-742`. Its tooltip (`:737-739`) is
  "Microphone input is clipping at 0 dBFS — lower Input Volume or your mic gain".
- **FEATURES and the self-test.** `docs/FEATURES.md:140` says "reach full scale after Input Volume". The
  self-test `settings-audio-clipping` finds the badge by its exact tooltip
  (`gpui-client/crates/decibell-settings/src/selftests/clipping.rs:9`, `:30`, `:151`).

**Can the badge tell the two cases apart?** Not from the core: it reports one bool. But the client knows the
Input Volume (`Shown::input_volume`, `audio.rs:54`, `:102`).

- **At Input Volume ≤ 100 %**, the only possible cause is the signal as delivered (the device, or the
  converter's level). The advice can be specific with no core change.
- **Above 100 %**, either cause is possible. Telling them apart would take a core change: the detector counting
  raw ≥ 32,700 separately and reporting a cause, carried by `VoiceEvent::InputLevel`, the core's event payload,
  the model's `InputLevel` and the mic test's flag. The advice for this case can name both causes in order
  instead.

**Change.** The counting stays as it is. The tooltip depends on the saved Input Volume:

- **Input Volume ≤ 100 %:** "The microphone's signal reaches full scale (0 dBFS) before Input Volume is applied —
  lower the mic's level in your system's sound settings, or move back from it".
- **Input Volume > 100 %:** "The microphone's signal reaches full scale (0 dBFS) — lower Input Volume; if it still
  clips, lower the mic's level in your system's sound settings, or move back from it".

The test is `input_volume > 1.0`. The saved value is rounded to 1 % steps (`actions/voice.rs:950-955`), so 1.0 is
exactly 100 %.

**Where and how.**

1. `audio.rs`, beside `auto_sensitivity_toggled` (`:396-402`): add
   `fn clipping_tip(input_volume: f64) -> &'static str` returning the two texts (as `const`s so the self-test can
   share them, e.g. `pub(crate)`).
2. `audio.rs:737-739`: `title_tooltip(clipping_tip(self.shown.input_volume))`.
3. `capture_chain.rs:1189-1191` (doc comment only): add "a gain below 1 doesn't lower the count: a signal that
   arrives clipped stays clipped".

**Tests.**

- **New unit test in `audio.rs`'s tests:** `the_clipping_tip_follows_input_volume` (0.5 and 1.0 give the first
  text; 1.01 and 2.0 give the second).
- **Core, in `clip_detector_ignores_stray_samples_and_holds_clipped_bursts`** (`capture_chain.rs:1863-1886`):
  after a `reset()`, a frame of full-scale samples at gain 0.5 still counts. This documents the decision.
- **`settings-audio-clipping`.**
  - Update the two tooltip constants (`clipping.rs:9`, `:30`). Today's steps run at 100 %, so they see the first
    text.
  - New step in the mic test: Input Volume 50 % (`actions::voice::set_input_volume(0.5, cx)`) and the 1.6-amplitude
    tone: the badge shows, with the first text. That is C-37's point: lowering Input Volume doesn't clear it.
  - New step: Input Volume 150 % and a 0.75-amplitude tone (clipped only by the gain: 0.75 × 1.5 = 1.125): the
    badge shows, with the second text. The same tone at 100 % shows none.
  - Put the Input Volume back to 100 %.
  - A change of Input Volume restarts the mic test (`audio.rs:181-187`): wait for its capture stream again, as at
    `clipping.rs:248-251`.

**Documents.**

- **`docs/FEATURES.md:140` (Clipping indicator).** "when three or more samples of a 20 ms frame (in Studio Mode,
  of its 1,920 interleaved samples) reach full scale (99.5 % of it) as the microphone delivered them, or after
  Input Volume when it is above 100 % (Input Volume below 100 % doesn't clear it: the signal was already clipped
  when it arrived), the meter turns red and a red Clipping badge shows, held 1.5 s. Its tooltip says what is
  counted: at Input Volume 100 % or less it advises lowering the microphone's level in the system or moving back
  from it; above 100 %, lowering Input Volume first."
- **`gpui-client/PARITY.md:150` (7.15).** Drop "Missing … a5" and add the new steps.
- **`gpui-client/HANDOFF.md:1748-1750`.** Built.
- **`gpui-client/docs/audit2-c.md:258` (C-37).** Outcome.

**Traps.**

- **What is heard.** Nothing: no change to the core's counting.
- **The test shares the text.** The self-test matches the tooltip by exact text: change the constants together.
- **Muted.** The badge is reset while muted. A test that mutes must not expect the second text.

**Open points.**

1. **The exact wording** of the two texts (above). *Recommend* them as written: short, and the first says what is
   counted.
2. **Telling the two causes apart above 100 %** (a core change). *Recommend* not now: the second text names both
   causes in the right order.

**Size.** Small: one helper and its use, one unit test, one core test line, two self-test steps.

---

## a7. Automatic input sensitivity: the texts, not the gate

**Decided.** `gpui-client/HANDOFF.md:1756-1760` (C-42, C-13). "The gate is not retuned."

- FEATURES 7.5 is corrected: with Standard noise suppression a slammed door or loud typing close to the
  microphone can get through, and Enhanced keeps them out. The ignored test
  `a_door_and_loud_typing_never_open_it_with_standard_noise_suppression` stays as the record.
- With suppression Off, the behaviour is kept, and the automatic switch's description says that it then only
  follows loudness and that steady noise can hold the microphone open.

**Today.**

- **The switch.** `gpui-client/crates/decibell-settings/src/tabs/audio.rs:1013-1031`. Its title is "Automatically
  determine input sensitivity". Its description (`:1018-1022`) is "Bypassed while Music / Studio Mode is active —
  using manual threshold below" in Studio Mode, and otherwise "Adapt to background noise and use speech
  detection to ignore clicks and bumps". It doesn't depend on noise suppression.
- **The suppression level** is in the same render: `s.ns` (`Shown`, `:62`, filled at `:110`). 0 is Off
  (`NsMode::from_level`, `:491-497`). The tab redraws on every settings change (its observer compares `Shown`,
  `:175-190`), so a description computed from `s.ns` follows a change of suppression at once.
- **The gate with suppression Off.** `run_ns` returns no speech probability when suppression is off
  (`crates/decibell-core/src/media/capture_chain.rs:915-918`). The automatic gate then opens on loudness alone:
  above the noise floor + 12 dB, kept within −50 … −24 dB (`:1013-1015`, `:1085-1092`). The floor adapts on
  frames not rated as speech, and goes up only while the gate is closed (`:1065-1076`).
- **What that lets through**, measured by audit C-13 (`gpui-client/docs/audit2-c.md:143`): typing and a door open
  it, and a −40 dBFS fan that starts after silence holds it open. The test
  `without_noise_suppression_the_floor_stays_below_speech`
  (`crates/decibell-core/src/media/auto_sensitivity_tests.rs:170-212`) prints these figures.
- **With Standard.** The ignored test is at `auto_sensitivity_tests.rs:156-168`, its `#[ignore = ...]` reason at
  `:162`.
- **FEATURES.** `docs/FEATURES.md:130` says "so clicks and bumps stay out".
- **The caption.** Under the bar in automatic mode it reads "Bar turns green when speech opens your mic"
  (`audio.rs:910-918`).

**Change.**

1. **The switch's description.** In Studio Mode, unchanged. With noise suppression Off (and not in Studio
   Mode): "With Noise Suppression off this only follows loudness — steady noise such as a fan can hold your mic
   open". Otherwise unchanged.
2. **`docs/FEATURES.md:130` (Input modes).** Replace the parenthesis after "on by default, native only:" with:
   "with noise suppression Standard or Enhanced the gate opens on the suppressor's speech probability measured
   against an adaptive noise floor, so steady noise, distant typing and most clicks and bumps stay out; with
   Standard a slammed door or loud typing close to the microphone can get through (RNNoise now and then rates
   them as speech), Enhanced keeps them out; with noise suppression Off there is no speech probability and the
   gate only follows loudness (the room's level + 12 dB, within −50 … −24 dB), so steady noise such as a fan can
   hold the microphone open, which the switch's description says".
3. **The gate, the thresholds and the tests' behaviour don't change.** The ignored test stays ignored.

**Where and how.**

1. `audio.rs`, beside `auto_sensitivity_toggled` (`:396-402`): add
   `fn auto_sensitivity_description(studio: bool, ns: u8) -> &'static str`. Use `NsMode::from_level(ns) == NsMode::Off`
   for the Off case.
2. `audio.rs:1018-1022`: call it with `(studio, s.ns)`. Record what is drawn for the self-tests:
   `decibell_shell::probes::text("audio-auto-sensitivity-text", ..)`.
3. `crates/decibell-core/src/media/auto_sensitivity_tests.rs` (comments only, no behaviour):
   - `:162`: the ignore reason becomes "kept by the owner's decision a7 (2026-12-05): with Standard a slammed door
     and loud typing open automatic sensitivity (56 and 179 of 300 frames); Enhanced keeps both out; FEATURES 7.5
     says so".
   - `:156-160`: drop "FEATURES 7.5 says clicks and bumps stay out".
   - The module doc (`:9-11`) and `:192`: "(C-13, a question for the owner)" becomes "(C-13, kept by decision
     a7)".

**Tests.**

- **New unit test in `audio.rs`'s tests:** `the_auto_sensitivity_text_follows_noise_suppression` (Studio Mode
  gives the Studio text whatever the level; level 0 gives the Off text; levels 1 and 2 give today's text).
- **`settings-audio-controls`** (`gpui-client/crates/decibell-settings/src/selftests/audio_controls.rs`), one
  added step: set noise suppression Off by its segment (`audio-ns:0`), read `audio-auto-sensitivity-text`, then
  set it back to Standard.
- **The core's automatic-sensitivity tests**, unchanged and still to pass: `speech_opens_the_gate_within_200_ms`,
  `a_fan_quiet_typing_and_with_enhanced_any_of_them_never_open_it`,
  `without_noise_suppression_the_floor_stays_below_speech`. The ignored one stays ignored.
- **The listening test.** b4 (`gpui-client/HANDOFF.md:1896-1902`) already says what Standard lets through.

**Documents.**

- **`docs/FEATURES.md:130`:** as above.
- **`docs/FEATURES.md:167` (Settings → Audio).** After "Automatically determine input sensitivity" (on), add "(its
  description says it only follows loudness while noise suppression is Off)".
- **`gpui-client/PARITY.md:140` (7.5).** Drop "Missing … a7".
- **`gpui-client/HANDOFF.md:1756-1760`.** Built.
- **Audit outcomes.** `gpui-client/docs/audit2-c.md:143` (C-13) and `:144` (C-42): decided a7, texts corrected,
  gate kept.

**Traps.**

- **The audio rule.** Nothing heard changes: the gate's code (`capture_chain.rs:1053-1099`, `TxGate`) must not be
  touched, nor the thresholds. Only texts and test comments change.
- **Studio Mode first.** The Studio text keeps priority (in Studio Mode the switch reads off and suppression is
  bypassed anyway).

**Open points.**

1. **The exact wording** (above). *Recommend* it as written.
2. **The caption under the bar** ("Bar turns green when speech opens your mic", `audio.rs:913`) is also wrong with
   suppression Off. *Recommend* "Bar turns green when your mic opens" in that case. It is small, but not in his
   answer: ask.
3. **The Standard description** still promises "ignore clicks and bumps", while loud typing gets through.
   *Recommend* leaving it, since he corrected FEATURES only. Ask if he wants "most clicks and bumps".

**Size.** Small: one text helper, comments, one self-test step.

---

## a22 (T-9). Your own name on its own line in voice

**Decided.** `gpui-client/HANDOFF.md:1801-1802`: "in voice the user panel grows by a line: the name and status
above, the four buttons below; unchanged outside voice" (`gpui-client/docs/audit2-themes.md:32`).

**Today.**

- **The panel** (`gpui-client/crates/decibell-shell/src/user_panel.rs:728-761`) stacks, top to bottom:
  - the update chip;
  - in a session, the session row (`:360-484`: channel name, STUDIO, stream count, Spatial Audio, latency) and
    the stream row (`:497-572`: Stream / Stop; channels only);
  - one row (`:760`) holding the identity on the left (`:610-660`: the 36 px avatar, then the name `:624-630`
    over the status line, a button that opens the status menu) and the controls on the right (`:662-723`).
- **The controls.** Disconnect / Hang up while `in_session` (`:667-686`; `in_session` is a channel or a DM call,
  `:286`), then mute (with the bubble, `:705-707`), deafen and settings. Each is 32 px (`size_8`, `:244`) with
  4 px gaps (`gap_1`, `:666`).
- **The width at the default 240 px sidebar.** The panel sits 8 px inside the sidebar on each side
  (`main_view.rs:182-184`), so it is 224 px wide and 198 px inside its border and `px_3` padding (`:732`,
  `:735`). Four buttons take 140 px, plus the 8 px gap, which leaves about 50 px for the identity. After the
  avatar and its gap, the name and status get about 6 px, hence "…". Outside voice (three buttons, 104 px) the
  name gets about 42 px.
- **What sits above it and follows its height.**
  - The panel measures itself and publishes its height (`PanelHeight`, `:36-47`; the measuring canvas
    `:739-755`).
  - The main view sets the panel's container to that height (`main_view.rs:179-187`).
  - Both sidebars pad their lists' bottom by height + 16 px: `channels.rs:1100` and `conversations.rs:39`,
    through `sidebar_frame` (`sidebar.rs:59-72`).
  - The same mechanism already absorbs the session and stream rows appearing on a join (one extra frame).
- **The "You're muted" bubble** is the mute button's child, `Placement::AboveCentered { gap: 4 }`
  (`user_panel.rs:131-133`, `:214`). It follows the button.
- **The status menu** opens 6 px above the identity's top (`:650-654`).

**Change.**

- **While in a session** (`in_session`: a voice channel or a DM call, exactly when the fourth button shows):
  - the identity takes a full-width row of its own (avatar, name, status line, still the status-menu button);
  - below it, 8 px lower (`mb_2`, as the rows above use), comes a 32 px row with the four buttons in today's
    order: Disconnect / Hang up, mute, deafen, settings;
  - the panel grows by 40 px (8 + 32). At larger text sizes the identity row is taller, and the measured height
    follows;
  - the name gets about 154 px at the default sidebar instead of about 6.
- **Outside a session**, nothing changes.
- **What moves.**
  - The sidebar lists' bottom padding grows by the same 40 px. This comes from the measurement, with no new code.
  - The bubble still pops above the mute button. That now puts it over the identity row (the bubble is about
    40 px tall and the identity row plus its gap 44 px, so it stays inside the panel) for its 3 s, not over the
    sidebar list.
  - The device menus on a right click of mute and deafen follow the buttons' bounds (`:257-261`).
  - The status menu opens above the identity row, which is now 40 px higher.

**Where and how.**

1. `user_panel.rs:662-723`: keep building the same four or three buttons, but give the container its style by
   case. In a session: `div().flex().w_full().items_center().justify_between()` with the four buttons. Otherwise
   today's `flex flex_none items_center gap_1` beside the identity.
2. `user_panel.rs:760`: replace the single row by case.
   - In a session: `.child(div().flex().mb_2().child(identity)).child(controls)`.
   - Otherwise: today's `.child(div().flex().items_center().gap_2().child(identity).child(controls))`.

   The identity keeps `flex_1 min_w_0` and its `-4 px` margins (`:640-641`). Optionally add `mr(-4)` in the
   full-width case so its hover background is symmetrical.
3. `user_panel.rs:618-631`: give the name / status column a probe for the tests: `.relative()` plus
   `crate::probes::probe("user-panel-name")`. The existing `user-panel-identity` probe exists only when central
   supports statuses (`:633-649`).
4. Nothing to change in `main_view.rs`, `channels.rs`, `conversations.rs` or `sidebar.rs`: the measured height
   carries the change.

**Tests.**

- **`gpui-client/crates/decibell-app/tests/theme_screens.rs` (`check_fixes`, `:172-212`), a T-9 arm.**
  - In the screens that are in a session (`main-server`, `toasts-main` (drawn over `main-server`,
    `decibell-app/src/capture_screens.rs:41-44`), `search-results` (in voice in Squad,
    `decibell-search/src/fixture.rs:2`), `voice-stage-4`, `voice-stage-live`, `voice-stage-streams`,
    `voice-focus`, `voice-spatial`, `call-stage`): `probe("user-panel-mute").top() >= probe("user-panel-name").bottom()`,
    and the name column is at least 120 px wide.
  - In `main-home` and `dm-plain`: the mute button's vertical centre lies within the name column's span (one row,
    as today).
  - Check `profile-popup` and `image-viewer` for a session before listing them; I didn't confirm their scenes.
- **Self-test `voice-join`** (`gpui-client/crates/decibell-voice/src/selftests.rs`, it clicks
  `user-panel-disconnect` at `:1217`): read the same two probes in voice (buttons below the name) and after
  leaving (one row).
- **Existing tests, to run again:** `voice-muted-bubble` (`selftests/indicators.rs:128-131`: the bubble's bottom
  at or above the mute button's top, centred on it: still true), `voice-mute`, `voice-devices` (the right-click
  device menus), and the T-2 check (`theme_screens.rs:196-200`).
- **By eye.** The capture set again, in all four themes: c1, `gpui-client/docs/captures.md`.

**Documents.**

- **`gpui-client/PARITY.md:175` (9.3).** Remove T-9 from "Missing" and name the theme_screens check.
- **`gpui-client/HANDOFF.md:1801-1802`.** T-9 built.
- **`gpui-client/docs/audit2-themes.md:32`.** T-9 outcome. Add a before / after strip in
  `gpui-client/docs/captures/fixes/` as T-1 to T-5 have (`captures.md:110-118`).
- **`docs/FEATURES.md`.** There is no row for the user panel. Add one sentence to 7.1 (Join / leave / switch,
  `docs/FEATURES.md:126`): "In voice or a call the user panel shows your name and status on their own line, the
  Disconnect, mute, deafen and settings buttons below."

**Traps.**

- **The panel is a cached view laid out at the measured height** (`main_view.rs:185-186`). Never hard-code
  40 px or a panel height. The growth is published by the measurement, one extra frame at a join or a leave,
  nothing per frame.
- **Keep the bubble a child of the `.relative()` mute button in both layouts** (`user_panel.rs:131-133`).
  Otherwise `AboveCentered` measures the wrong bounds on its first frame.
- **Self-tests that click sidebar rows near the bottom while in voice now have 40 px more panel over the list**
  (e.g. `voice-member-drag`, the joins at 800 × 600, `selftests.rs:1963-1966`). Run the voice self-tests.
- **Narrow sidebars.** At the narrowest sidebar (180 px) the panel's inside is 138 px. Four buttons with today's
  4 px gaps need 140, which is why the recommendation is `justify_between` (128 px of buttons, gaps shrink).
  Today, at that width, the shared row already overflows.
- **What is heard.** Nothing: layout only.

**Open points.**

1. **In a DM call too.** *Recommend* yes: "in voice" is read as `in_session`, which is exactly when the fourth
   (Hang up) button appears.
2. **The button row's arrangement.** *Recommend* the four buttons spread evenly (`justify_between`) in today's
   order. The alternatives are right-aligned with 4 px gaps (overflows at 180 px), or Disconnect alone at the
   left.
3. **Where FEATURES records it.** *Recommend* row 7.1, as above.

**Size.** Small: one row split into two in `user_panel.rs`, a probe, one capture-test arm, captures redone.
