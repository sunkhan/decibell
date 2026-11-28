# Round 2, app / settings / shell (§9): what is left

Worktree `.worktrees/r2-app`, branch `wip/r2-app`. Slice A (2026-11-28) finished the items of the first WIP
commit and rows 9.1–9.6; rows 9.7–9.14 are the later slice.

## Done in slice A

- **A modal keeps a dropped focus** (`decibell-ui/src/modal.rs` `topmost_modal`, `decibell-app/src/root.rs`
  `take_focus`): `root-modal-blur`.
- **One opener for every URL** (`decibell_ui::open_external`, stand-in `ExternalOpener`): `links-open`
  clicks a link in a channel message and in a DM (alice; both messages deleted again).
- **Feature inits register once** (`decibell_shell::first_registration`): `features-init-twice`.
- **The core's `decibell-audio` guard**: written up in HANDOFF §5 (the second item), not changed.
- Rows 9.1–9.6: see PARITY (Status / Evidence) for the tests.

## "Connection closed" after a sign-out and sign-in in one process

Found (2026-11-28, `dm-e2ee-keys` with the app's log teed to a file; the headless client alone never met it):
central closes a session on a packet that needs a JWT and has none, and the core's `password_login` puts the
new connection in `s.central` before the login reply sets `s.token`; a request in that window (the last
session's views ask as soon as the model changes) gets the session dropped. The core fix is described in
HANDOFF §5 (first item), not made. The model side is fixed: a failed peer-state request is asked again at
the next `want` and at the next sign-in (`decibell-home/src/e2ee.rs`, unit test).

## Left for the later slice (rows 9.7–9.14)

From each row's Evidence cell and audit C §2:
- 9.7: a cap changed during a running transfer; Chromium's number input spin buttons and wheel (not built:
  build them, or a quirk row 65–70 with the owner's say).
- 9.8: the AV1 / H.265 switches and their rollback toast, Refresh, Take stream with me.
- 9.9: Check now, Restart and the release page clicked in About, against `release_e2e.py`'s fake GitHub (the
  release page goes through `decibell_ui::open_external` now, so a dev-build stand-in can record it).
- 9.10: the rail's hover / focus labels, user Settings and Channel Settings below 1024 px, Server Settings'
  window-level shake, the X11 minimum measured.
- 9.11: the user panel's update chip; mode detection runs (deb, AUR, read-only AppImage); `release_e2e.py` in
  CI (GPUI's wgpu context takes GL and CPU adapters unless `reject_software`, so Xvfb + Mesa should render;
  the cost is a second release build with `--features dev`; nothing added to `gpui-release.yml`).
- 9.12: the join dialog with central down and with an auth error.
- 9.13: no attention request while the window is focused.
- 9.14: owner items only (a real Sentry receipt, a Windows SEH record).
