# Sign-in / accounts pass: what is left after round 2 (2026-11-29)

Round 2's rows are done: PARITY 1.4, 1.5, 1.8, 1.9 and 4.6. Their self-tests passed on a no-LTO release
build: `accounts-copied-install`, `accounts-own-profile-sync`, `accounts-revoked-community`,
`accounts-community-cert`, `settings-log-out-voice` and `voice-log-out-stream`. What each one asserts is in
PARITY's Evidence cells and in the tests' `about` texts.

`accounts-community-cert` runs an unlisted throwaway community named `si-<hex>`, with the description "test:
certificate mismatch". The test stops it and removes its data directory whatever happens. Central keeps one
community row per run, which can't be removed without touching central's database. Its invite lapses an hour
later. The community's log is line-buffered through `stdbuf`, as `tools/dev/stack.py` does; without it, the
registration line never reaches the log while the server runs.

## Set aside for a later step

- **The harness probe's missing insets.** The fix: the probe canvas in `decibell-harness/src/probes.rs` gets
  `.absolute().top_0().left_0().size_full()`. A debug build before the fix passed these probe-clicking tests:
  `shell-navigate`, `settings-open`, `friends-flow`, `servers-browse-join`, `channel-create-delete`,
  `voice-join` and `status-custom`. The "after" run is still to do. A copy of the patch is in
  `~/.cache/decibell-dev/scratch/r2-signin/side-items/`.
- **Tab selecting a field's text.** What Chromium does, with real key events:
  - Tab or Shift+Tab into an `<input>` selects all of it, password fields included, even after the caret
    was moved.
  - A `<textarea>` keeps its earlier selection.
  - A click puts the caret where you click.
  - Script `focus()` restores the earlier selection.

  Plan:
  - Add a thread-local `KEYBOARD_FOCUS: Cell<Option<FocusId>>`, set by a `decibell-text` helper around
    `focus_next` / `focus_prev`, and only when the focus moves.
  - Call that helper from `decibell-ui`'s `focus_navigation` and `modal.rs`'s `trap_tab`.
  - `InputState::focused` always takes the flag and selects all of a single-line field it names.

  The capture page is in the same scratch directory.
- **The certificate dialog's Cancel / Trust buttons against Electron's.** Not started. This needs a capture
  pair in the seven themes.

## Noticed, not changed

The servers store only merges: leaving a community disconnects it, but its entry stays in `servers()`.
The tests check the connection, not the list. Whether that matches Electron's server bar after a leave is for
the communities pass.
