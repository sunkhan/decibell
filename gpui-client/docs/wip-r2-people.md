# WIP: round 2 of the people pass (`wip/r2-people`)

Rebased on `gpui-client` at `bd662c6e` (2026-11-28). After the rebase,
`tools/heavy.sh --light cargo check --workspace --all-targets` passes with nothing to fix and no new
warning in the crates this branch touches. **None of the round 2 tests has run yet.** I stopped two
release builds for the self-tests: the first hit its `timeout 7000` while fat LTO was linking, and the
coordinator ended the second. No PARITY cell is updated yet.

## Commits (all written and compile-checked)

- `38e08f48` avatar-file-chooser (PARITY 2.1): `crates/decibell-app/src/avatar/chooser.rs` (`parent`,
  `check`, `choose_and_save`), `fake_file_chooser_portal.py`, registered in `avatar/selftest.rs`.
- `552efc81` the 2.8 and 2.2 tests:
  - **Quoted reply line (2.8)**, run by `user-menu-moderation`: `crates/decibell-home/src/selftests.rs`
    `own_nickname_in_rows`. It posts alice's message and her reply to it in #off-topic, checks the
    header and the quoted line, then deletes both. `nickname_reaches_rows` / `set_and_check` put the
    nickname back after a failure.
  - **Voice tiles, focused stream and mini-player (2.8)**: the new `people-voice-nickname`
    (`selftests/people.rs` `check_voice_nickname`, parent `voice_parent`). Afterwards it always clears
    perf4's nickname in Daily Gaming.
    - Text probes: `voice-tile-name:{uid}` and `stream-tile-label:{uid}` (`decibell-voice/src/tiles.rs`),
      `focus-label` (`focus.rs`), `mini-name` (`mini.rs`).
    - Headless steps: `nickname <community> <text|->` and `rename <new> <password>`
      (`decibell-model/src/bin/headless/live.rs`).
  - **Audit log (2.8)**, run by `members-nickname` (check `members-nickname-own`):
    `decibell-server-settings/src/selftests.rs` `check_nickname_own` with `AuditLogTab::shown_member`
    (`server/audit.rs`). It puts the nickname back on failure. The `plain` edit there is compile-checked
    by the workspace check above.
  - **Moved stream (2.2)**, run by `people-popout-stream`: perf4 stops in Lounge and streams again in
    Squad. The section must read #Squad, and the hook `profile-popup-polled`
    (`decibell-home/src/profile/popup.rs`) must go from `voice-lounge` to `voice-lounge-2`. The click
    then joins Squad.
  - **Rename (2.2)**, run by `people-profile`: B (a throwaway) renames to `<name>r` and back while its
    popout is open. The test checks `ProfilePopup::placeholder_name()`.

## Self-tests to run (one batch)

```
tools/selftest.sh [--bin target-nolto/release/decibell] avatar-file-chooser people-voice-nickname people-popout-stream people-profile user-menu-moderation members-nickname profile-popup dm-quick-send
```

These are the new tests, the ones whose code changed, `profile-popup` (because `popup.rs` changed) and
`dm-quick-send`, which the 2.2 cell should cite once it has run on this build. The headless binary
beside the app must be built from this branch, because two of its steps are new.

## Left after the batch

- Fix what fails.
- PARITY rows 2.1, 2.2 and 2.8, Status and Evidence cells only:
  - 2.1 becomes `done` when `avatar-file-chooser` passes. The owner keeps one line: the real dialog on
    KDE / GNOME shows the Images filter.
  - 2.2 cites `dm-quick-send` for the quick DM.
- The final checks: the three `cargo check --locked` configurations, then clippy and the unit tests of
  decibell-app, -home, -model, -server-settings and -voice. No `cfg(windows)` code was touched, so
  `win-check` isn't needed.
- Delete this file once the list above is empty.

## Things to watch

- The fake portal owns `org.freedesktop.portal.Desktop` on a private `dbus-daemon` with no service
  directories. It answers the Properties `version` with 4 and emits `Request.Response` 150 ms after it
  returns `/org/freedesktop/portal/desktop/request/<sender, ':' dropped, '.'→'_'>/<handle_token>`.
  GPUI asks for it through ashpd (`vendor/gpui-src/crates/gpui_linux/src/linux/platform.rs` ~830:
  title "Open File", `current_filter` = the first filter; a non-zero code means cancelled).
- Not yet known: whether the app's other bus users behave on an empty bus, and whether ashpd accepts
  the request path.
- Lounge = `voice-lounge` and Squad = `voice-lounge-2` (`tools/dev/seed.py`). Both are shared with the
  voice agent's tests.
- `people-profile`'s rename uses both of B's renames for the day. B is a new throwaway each run, so a
  rerun is safe.
