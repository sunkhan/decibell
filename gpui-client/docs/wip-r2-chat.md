# Text chat, round 2 (`wip/r2-chat`, `wip/r2-chat-b`, `wip/r2-chat-c`): what is left

Slices A (rows 5.4, 6.1–6.5, 6.15), B (6.6–6.12, 6.16, the image viewer's captures) and C (6.7's 4:2:2 / 4:4:4
video and the cards' captures; 6.12's reconnect) are done as far as one Linux machine with the local stack can take
them; `PARITY.md` has each row's tests and results. What is left:

## Open work (a session here can do it, after a decision)

- **6.7, the playing card's capture** needs a GPUI patch: a `decibell_video::Still` holds textures on the device its
  frame was made on, and the headless renderer's device is private to `gpui_wgpu` (`WgpuContext::new_headless`
  never publishes it as `shared_context()`), so a still made in a capture draws nothing there. With the patch (the
  headless context made the shared one, test-support only), a fixture hook in `playback.rs` can show a playing card
  with a `Still` for its picture, paired with Electron's card after a press on play.
- **Inset shadows under the border** (every bordered element with one, light themes): GPUI paints inset shadows
  from the border box, CSS from the padding box, so `shadow-raised`'s `inset 0 0 0 1px` hairline lands under a 1 px
  border (`docs/media-design.md` §8). A GPUI patch (`paint_inset_shadows` inside the border widths) or a
  `decibell-ui` helper that widens an inset layer by the element's border; either touches every such element's
  captures.
- **`tabular-nums`**: Electron sets it in 56 places; the text engine makes a tabular face (`Engine::tabular`, used
  by the image viewer and now the media cards' sizes and times). The other places (message times, member counts,
  transfer sizes, the call timer…) are other rows' to check against their captures.
- **Capture pairs** (how the viewer's and the cards' were made, for the next screens): `tools/electron-captures/run.sh
  --pages image-viewer,image-viewer-zoomed` (or `content-attachments,content-attachments-tall`),
  `decibell-capture --screen image-viewer --all-themes` (the tall attachments page with `--size 1280x3400`, renamed
  `content-attachments-tall-<theme>.png`), `pairs.mjs`. A worktree needs `electron-client/node_modules` and
  `src/components/emoji/twemoji-data.json` linked from the main tree, and the content pictures exported first
  (`cargo run -p decibell-chat-content --features fixtures --bin decibell-content-fixture -- tools/electron-captures/pages/fixtures
  tools/electron-captures/.work/content-files`), or the Electron pages show "Couldn't load the original" and every
  theme differs by 15–29 %.

## Learned in slice C

- **An unanswered question is not an answer**: a history request is abandoned (answered with nothing) when its
  connection authenticates again, so "no reply" after a drop says nothing about what the server holds. The echo
  watchdogs ask again when the connection dropped or re-authenticated meanwhile (the resync epoch moved).
- **Pairing one element inside a long page**: Chromium places rows at fractional y (a card's bar started at
  2164.56), the GPUI list on whole pixels, so crop each element and search a few pixels of offset before counting
  (`~/.cache/decibell-dev/scratch/r2-chat/cards/regions.py` did it); `_content.tsx` now reports the media cards'
  boxes and line heights (`cards` in the page's JSON).
- **A player reports only "This video can't be decoded on this device"**: why the hub gave a decoder up is in the
  stream's stats (`fallback_reason`) and events, which the player does not expose; check reasons in the hub's units
  (`Scripted` backend), not through a player.
- **Perf runs on a new clip**: `tools/perf/media-clips.sh` makes it (synthetic, in `~/.cache/decibell-dev/perf-media`);
  `GPUI_BIN=<target-nolto>/release/decibell TMPDIR=<scratch> tools/perf/scenarios.sh <client> media-play-<clip>` under
  the self-test lock and a `heavy.sh` slot. The owner's Discord at 130–145 % of a core was the machine's load.

## Learned in slice B

- **A failed upload alone never shows its row**: with nothing else to send, the bubble goes in the same update
  as the failure (Electron's too). The 413 row is visible only while another file of the same message uploads
  (`composer-upload-refused` caps uploads at 100 KiB/s and sends a small file beside the refused one).
- **Dropping a community connection without root or a server restart**: shut this process's own socket through
  `/proc/self/fd` and `/proc/self/net/tcp` (`TcpStream::from_raw_fd`, `shutdown`, `into_raw_fd`); the core sees
  its read loop end and reconnects after 0.5–1.5 s. To hold it down across a moment, shut every new socket
  every 5 ms (`composer-echo-reconnect`).
- **The fixture child's main window draws the fixture shell**: a fixture test can seed a screen's state into the
  running app (`transfers::screens::seed`) and press probes there, no second window. Let the panel's entrance
  finish (`settle`) before pressing.
- **Opens, reveals and browser links in tests**: `transfers::DesktopSink` (fixtures only) and `decibell_ui::ExternalOpener`
  record instead of handing the path or URL to the desktop.
- **A cache keyed on the item alone outlives a theme change**: the viewer's wash was made once per picture, so
  `--all-themes` (and a theme switch with the viewer open) kept the first theme's filters; it is keyed on the
  theme too now. Look for the same in other per-item bitmaps made from theme values.
- **A probe after its element's text in a block `div` is drawn one line low**: an absolute child without
  offsets takes its static position (below the label). Put the probe first, or in a flex container.
- **Self-test binaries without LTO**: `CARGO_TARGET_DIR=target-nolto CARGO_PROFILE_RELEASE_LTO=false
  CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 tools/heavy.sh cargo build --release …` rebuilds the app in about
  25 s against 7+ minutes with fat LTO (and much less memory); `tools/selftest.sh --bin
  target-nolto/release/decibell`. The code is the same; timing bounds are best judged on the real build too.
- **Heavy builds when several agents build at once**: the build slice counts page cache, sits at its ceiling and
  thrashes (a one-minute crate taking 20 CPU-minutes). A build that is stale anyway is better stopped (only your
  own PIDs) than left to slow everyone.
