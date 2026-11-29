# wip-r2-voice: round 2 of the voice / screen-sharing rows

Rows 7.1–7.11 and 8.1–8.8 are where `PARITY.md` says (slices A, B, C on `wip/r2-voice*`, the last gaps on
`wip/r2-streams`, 2026-11-29): every one is `done` or `needs owner` with the owner's steps. Nothing of these
rows is left to build or test here. What is left is moving the lessons below into HANDOFF §5 when this lands.

## Left

- `voice-mute` failed three times once on a copied build (slice A); not seen since.
- The core's codec-0 announcement is already among HANDOFF's "core changes described and not made".

## Learned (for HANDOFF §5)

- **A test probe must cover its element**: `decibell_harness::probes::probe` is an absolute child, and taffy
  puts an absolute child without insets at its static position, which in a block box (GPUI's default display)
  comes after its in-flow siblings. A probe placed after a child read one child-height below its element
  (the device menu's list); it is pinned to the corner now. A probe inside a scroll box scrolls with it: a
  box's visible bounds take a probe on a wrapper around it (`stream-audio-apps`, `device-list`).
- **A probe keeps its last bounds after its element is gone**: `probes::forget(key)`, draw, then read it, to
  know whether something is drawn now; inside a cached view a forgotten probe comes back only when the view
  renders again, so pair an "absent" check with something that fails safe (`voice-stream-gate` reads the
  dock's width back).
- **GStreamer's live `pipewiresink` stalls PipeWire for new streams here**: while one ran, new capture streams
  timed out ("PulseAudio: Unable to create stream: Timeout") and the session's capture never opened. Test
  tones are `pw-play` of a written WAV, its node named as an app with `-P '{ application.process.binary = … }'`.
- **The core's stream-sound tap leaves out the app's whole process tree**: an app whose sound a test wants
  captured must be started by the parent, never by the check inside the app.
- **The default role's id isn't 0** on the stack (`everyone` is 1 in Daily Gaming): take it from the role
  list (`is_default`), as the headless `channel-everyone` does.
- `TestCx::keystroke` sends the key down only; a keyboard click (Enter / Space on a focused element) fires on
  the key up: use `TestCx::press`. `TestCx::mouse_up` always says click count 1: a double click's release
  needs its own `MouseUpEvent { click_count: 2 }`.
- A listener a view registers with `window.on_key_event` in a canvas missed Escape while the view drew in a
  deferred layer (fullscreen); the root's key handler sees it. Route window-wide keys through the root
  (`decibell-app/src/root.rs`), as the call stage does.
- A notifying view renders its ancestors (GPUI marks the dispatch path dirty); what they draw uncached renders
  too. Cache whatever has its own watches (`CachedOverlay` in `decibell-voice/src/lib.rs`, the dock at
  `Dock::size`).
- A sink's monitor is not in the input device list (as `enumerateDevices`): the tests set it by name.
