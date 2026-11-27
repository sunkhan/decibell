# WIP: round 2 of the people pass (`wip/r2-people`)

Stopped 2026-11-27 at the owner's request, in the middle of the first release build. **Nothing
written in round 2 has run yet**: every new or changed self-test below is compile-checked only
(`cargo check` of the touched crates with their `fixtures` / `dev-local` features; the last small
edit, the `plain` name in `decibell-server-settings/src/selftests.rs` `check_nickname_own`, was not
compiled). No PARITY cell is updated yet. No process, null sink or private bus is left running; no
test ran, so no nickname was set.

## Commits

- `f7a686a5` avatar-file-chooser (item 3, PARITY 2.1)
- `e5392db3` the 2.8 and 2.2 tests (items 1 and 2)

## Items

| Item | State | Where |
|---|---|---|
| 3. 2.1 file chooser | **written, not run** | `crates/decibell-app/src/avatar/chooser.rs` (`parent`, `check`, `choose_and_save`), `fake_file_chooser_portal.py`, registered in `avatar/selftest.rs` `selftests()` / `checks()` |
| 1. 2.8 quoted reply line | **written, not run** | `crates/decibell-home/src/selftests.rs` `own_nickname_in_rows` (now posts her own message + a reply to it in #off-topic, checks, deletes both) and `nickname_reaches_rows` / `set_and_check` (puts the nickname back after a failure) — run by `user-menu-moderation` |
| 1. 2.8 voice tiles / focused stream / mini-player | **written, not run** | new self-test `people-voice-nickname`: `crates/decibell-home/src/selftests/people.rs` `check_voice_nickname`, parent `voice_parent` (clears perf4's nickname in Daily Gaming afterwards, always); text probes `voice-tile-name:{uid}`, `stream-tile-label:{uid}` (`decibell-voice/src/tiles.rs`), `focus-label` (`focus.rs`), `mini-name` (`mini.rs`); headless step `nickname <community> <text\|->` (`decibell-model/src/bin/headless/live.rs`) |
| 1. 2.8 audit log | **written, not run** | `members-nickname-own`: `crates/decibell-server-settings/src/selftests.rs` `check_nickname_own` (Audit Log tab open, alice's nickname set by request and put back, `AuditLogTab::shown_member(uid)` in `server/audit.rs`; puts it back on failure) |
| 2. 2.2 poster follows a moved stream | **written, not run** | `people-popout-stream`: `check_popout_stream` (perf4 stops in Lounge, streams again in Squad; hook `profile-popup-polled` in `decibell-home/src/profile/popup.rs` must read `voice-lounge` then `voice-lounge-2`; the click now joins Squad) |
| 2. 2.2 placeholder follows a rename | **written, not run** | `people-profile`: B (throwaway) renames to `<name>r` and back while A has B's popout open (`ProfilePopup::placeholder_name()`); headless step `rename <new> <password>` |
| 2. 2.2 `dm-quick-send` | not started | the coordinator hadn't said the DM pass's fix landed: cite it in the 2.2 cell once it has, else say it's merged elsewhere |
| 4. 2.4 cell text | not started | evidence: the pushing-source unit tests + `idle-x11`; KWin virtual mode not retried; keep the owner's steps exact |
| 5. run `picture-editor`, `call-ring`, `attention`, `join-status-picker`, `dm-send-receive` | not started | |
| 6. PARITY 2.1–2.8 Status / Evidence | not started | Windows cells are another agent's |
| Final checks | not started | workspace / dev-local / ship checks, `tools/heavy.sh tools/win-check.sh`, clippy, unit tests, every new/touched self-test twice |

## Next session

1. `tools/heavy.sh cargo build --release -p decibell-app -p decibell-model --features decibell-app/dev-local --bins`
   (one slot for both binaries), then `tools/selftest.sh avatar-file-chooser people-voice-nickname
   people-popout-stream people-profile user-menu-moderation members-nickname` twice, fix what fails.
2. Then items 5, 4, 6, the final checks, the report.

## Things learned / to watch

- GPUI's Linux `prompt_for_paths` (`vendor/gpui-src/crates/gpui_linux/src/linux/platform.rs` ~830) asks
  the portal through ashpd: `OpenFile` with title "Open File", `modal`, `multiple`, `directory`,
  `filters` and `current_filter` = the first filter; a non-zero response code is a cancel (`Ok(None)`).
  The fake portal owns `org.freedesktop.portal.Desktop` on a private `dbus-daemon` with no service
  directories, answers Properties `version` = 4, and emits `Request.Response` 150 ms after returning the
  request path `/org/freedesktop/portal/desktop/request/<sender without ':' , '.'→'_'>/<handle_token>`.
  Unverified until it runs: whether the app's other bus users (shortcuts portal, notifications) behave
  on an empty private bus, and whether ashpd accepts the fake's request path.
- The voice-nickname test assumes `actions::servers::go_home` while watching brings up the mini-player
  and that `mini-name` is drawn there; perf4's tile label is the account name "perf4".
- Daily Gaming's voice channel ids: Lounge = `voice-lounge`, Squad = `voice-lounge-2` (`tools/dev/seed.py`).
- `people-profile`'s rename uses both of B's renames for the day; B is a fresh throwaway per run, so a
  rerun is fine.
