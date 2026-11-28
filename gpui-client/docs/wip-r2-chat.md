# Text chat, round 2 (`wip/r2-chat`, `wip/r2-chat-b`): what is left

Slices A (rows 5.4, 6.1–6.5, 6.15) and B (6.6–6.12, 6.16, the image viewer's captures) are done as far as one
Linux machine with the local stack can take them; `PARITY.md` has each row's tests and results. What is left:

## Open work (a session here can do it)

- **6.7, 4:2:2 / 4:4:4 video** is refused at the demuxer ("Unsupported format (codec, not 4:2:0)"); Chromium
  plays it in software at full chroma. A choice first (`docs/media-design.md` §8): chroma downsampled to 4:2:0 in
  the software decoder (small; drops colour resolution Chromium keeps), or 4:4:4 / 4:2:2 slots and shaders on
  every GPU path. Then a test clip (`ffmpeg -f lavfi -i testsrc … -pix_fmt yuv444p`, the system has ffmpeg) and a
  `media-*` test.
- **6.7, the cards' captures** in seven themes beside Electron pages: a capture renders one headless frame and
  decodes no picture, so a screen needs a `decibell_video::Still` filled from a fixture frame (the poster and the
  stage both draw one), and an Electron twin page showing the same frame.
- **`tabular-nums`**: Electron sets it in 56 places; the text engine can now make a tabular face
  (`Engine::tabular`, used by the image viewer's header, size, counter and zoom). The other places (message times,
  member counts, transfer sizes, the call timer…) are other rows' to check against their captures.
- **Capture pairs** (how the viewer's were made, for the next screens): `tools/electron-captures/run.sh --pages
  image-viewer,image-viewer-zoomed`, `decibell-capture --screen image-viewer --all-themes`, `pairs.mjs`. A
  worktree needs `electron-client/node_modules` and `src/components/emoji/twemoji-data.json` linked from the main
  tree, and the content pictures exported first (`cargo run -p decibell-chat-content --features fixtures --bin
  decibell-content-fixture -- tools/electron-captures/pages/fixtures tools/electron-captures/.work/content-files`),
  or the Electron pages show "Couldn't load the original" and every theme differs by 15–29 %.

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
