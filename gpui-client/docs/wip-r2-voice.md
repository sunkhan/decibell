# wip-r2-voice: round 2 of the voice / screen-sharing rows

Branch `wip/r2-voice`. Slice A (rows 7.1–7.6, 2026-11-28) is done to the state PARITY rows 7.1–7.6 give;
this note lists what slice A left and what the later slice (rows 7.7–7.11, 8.x) starts from.

## Left from slice A

- **7.4, the voice-activity threshold's push.** `apply_voice_prefs` sends it after a join, Settings → Audio
  on a drag; the core neither logs nor reports it (`[pipeline]` logs AEC / NS / AGC and the bitrate only,
  `crates/decibell-core/src/media/pipeline.rs` ~544). Check it by behaviour: unmuted in a session on the
  test sink, play a tone into the sink (heard through its monitor, our input) at a level between two
  thresholds; our own speaking flag (`live.voice.speaking`) is on below the tone's level and off above it.
- **7.6, a click on a device menu's row.** In `voice-devices` the menu opens on a right click and lists
  the devices, but the rows' probes (and the list's, `device-list`) were recorded at the button's top-left
  and running past the window's bottom (list at y 748–988 in an 820 px window, the button at y 749), and a
  click there picked nothing. Either the menu really is placed at its anchor (then a product bug: it should
  open upward, `menus.rs` `floating` → `decibell_ui::Placed` with `Placement::Menu { prefer: Above }`) or
  the probes record before `Placed` moves its child. Look at a screenshot of the open menu first. The
  test's row-clicking code was taken out (git history of `selftests.rs`, `pick_device`).

## Written in slice A for the later slice (already passing)

- `voice-two-streams` also covers 7.8 (our deafen seen in perf5's roster), 8.4 (Watch too, Stop, Switch,
  viewer counts reaching the roster, a focused fullscreen stream ending, or its streamer leaving: fullscreen
  left, focus and watch cleared, the stop sound) and 8.6 (perf4's poster on its unwatched tile, sent by
  the headless step `stream-thumbnail`).
- `voice-focus-view` covers 8.4's back to the grid by Escape and the overlays at rest.
- `voice-processing` checks the user panel's "Call · perf4" (quirk #71).
- Headless steps: `stream-thumbnail <jpg>`, `channel-bitrate <channel> <kbps>` (an admin edit; alice has no
  E2EE keys on the test central: start her with `Peer::start_plain`, never `e2ee-ready`).

## Not started (the later slice)

- The rest of 7.7–7.11 and 8.x as their Evidence cells list (7.7 local mute row and gains reaching the
  engine; 7.8 server deafen, Move to…, the no-SPEAK mic; 7.9 the header's MLS badge states; 7.10 ping
  colours; 7.11 leave / answer / decline by hotkey; 8.1 STREAM gating, Advanced writing to settings, the
  Windows fixture grid; 8.2 the capture-ended / encoder-failed toasts; 8.3 stream audio; 8.5 the
  mini-player's ×, drag / flick, resize, saved corner and width; 8.7 a failed carry).
- HANDOFF §5: the core's codec-0 announcement (`crates/decibell-core/src/api/streaming.rs` ~418–420:
  `announced_codec = if args.initial_codec == 0 { 0 } else { started.codec }`; the community maps a chosen
  0 to H.264, `src/community/main.cpp` ~2026–2033; fix: announce `started.codec`; Electron's whole bar; the
  core left alone), and `voice-mute` failing three times once on a copied build (not seen since).
- HANDOFF §5's item "Tooltips and toast wording … left to the voice rows" is already true in the code.

## Learned

- `TestCx::keystroke` sends the key down only; a keyboard click (Enter / Space on a focused element)
  fires on the key up: use `TestCx::press`. `TestCx::mouse_up` always says click count 1: a double click's
  release needs its own `MouseUpEvent { click_count: 2 }`.
- A listener a view registers with `window.on_key_event` in a canvas missed Escape while the view drew in
  a deferred layer (fullscreen); the root's key handler sees it. Route window-wide keys through the root
  (`decibell-app/src/root.rs`), as the call stage does.
- A notifying view renders its ancestors (GPUI marks the dispatch path dirty); what they draw uncached
  renders too. Cache whatever has its own watches (`CachedOverlay` in `decibell-voice/src/lib.rs`, the dock
  at `Dock::size`).
- A sink's monitor is not in the input device list (as `enumerateDevices`): the tests set it by name.
- `NullSink::unload` checked "still listed" by substring: a second sink of the same process
  (`<name>-second`) made it fail; it compares the exact name now.
- A release build here takes up to an hour while another agent builds: iterate on the debug build
  (`tools/selftest.sh --bin target/debug/decibell`, the headless client beside it) and build release once.

## Slice B (rows 7.4, 7.6–7.11), branch `wip/r2-voice-b`: done

Run 2026-11-29 (a no-LTO release build): every new and touched self-test passed (`voice-join voice-member-drag
voice-devices voice-hotkey-actions voice-user-gain voice-golive-dialog voice-watch voice-two-streams call-out`).
PARITY rows 7.4, 7.6–7.11 updated (7.9, 7.10 done; the rest needs owner, with the steps).

- The device menu's rows aren't clicked by `voice-devices`: inside the placed, scrolling menu their probes
  (and the list's) don't match the card's placed bounds (card 470–748 above the button, the list's probe at
  748–988). The card itself is placed right since the fix in `menus.rs`. Why the inner probes are off is a
  harness question (probes in a `Placed` child inside a deferred layer), open.
- The user menu stays open after its Mute toggle (the test closes it).

## Slice C (rows 8.1–8.7), branch `wip/r2-voice-c`

Run 2026-11-29: `voice-mini-player voice-golive-dialog voice-watch voice-two-streams` passed. Left:

- **8.1, STREAM gating**: needs a voice channel where an account with keys lacks STREAM. Either a seeded
  channel (a change to `tools/dev/seed.py`, the owner's call) or a headless step that sets a member
  overwrite, plus a cleanup that runs even after a failed test (a second headless process in the test's
  error path).
- **8.1, the Windows source grid**: `DECIBELL_GO_LIVE_SOURCES=fixture` draws it on Linux; a self-test
  pressing a source and Go Live becoming enabled is not written (`sources/windows.rs` untouched).
- **8.3 stream audio**: not started. A tone played into the test's null sink by a process of the
  test's, Go Live through the fake portal in "Only these", the app row appearing, a tick saved,
  the 2 s refresh, changes while live.
- **The device menu's inner probes** (slice B): the card's probe is placed right (470–748 above the
  button), the probes inside it lie one card-height lower (the list at 748, a row at 772), and a click
  there misses. Whether a click where a row is *drawn* works is the owner's check (row 7.6); the cause in
  the harness (probes in a `Placed` child of a deferred layer) is open.
