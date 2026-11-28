# WIP: round 2 of the sign-in / accounts pass (PARITY 1.4, 1.5, 1.8, 1.9, 4.6), stopped 2026-11-28

Branch `wip/r2-signin` (worktree `.worktrees/r2-signin`), rebased on `gpui-client` at `bd662c6e`. All of it is
**written and committed. It compile-checks**: `cargo check --workspace --all-targets`, and
`-p decibell-app --features dev-local --all-targets`. **None of the new self-tests has run yet.** The release
build was stopped while linking. The final checks haven't run: the three `cargo check --locked`
configurations, clippy and unit tests. PARITY rows aren't updated yet: update them from the test results
(Status and Evidence cells only).

## Commits

- `04af1061` decibell-headless: the steps `rename <name> <password>`, `avatar <jpeg|->`, `wait username <name>`,
  `connect <host:port>` and `invite-create <community> <seconds>`. The last one prints `INVITE <code>`.
- `6a8559bf` covers PARITY 1.4, 1.5, 1.9 and 4.6. The tests are in `decibell-shell/src/device_tests.rs`, with
  the JPEGs in `decibell-shell/assets/selftest-avatar-{a,b}.jpg`.
- `10a52fbf` covers PARITY 1.8: `decibell-settings/src/selftests/accounts.rs` and
  `decibell-voice/src/selftests.rs`.

## Self-tests to run (all new; build with `dev-local` plus the headless client)

```sh
tools/selftest.sh [--bin <decibell>] accounts-copied-install accounts-own-profile-sync accounts-revoked-community \
    accounts-community-cert settings-log-out-voice voice-log-out-stream
```

What each one asserts:

- **`accounts-copied-install`** (1.4): a headless client is started with the app's `device_id` copied into its
  profile. The app is sent `SESSION_CLOSED {REPLACED}`. Its config's id is renewed, `resync_epoch` goes up and
  it stays signed in with no notice. The device list then shows a new row whose id differs from the old one,
  and two devices in all. Electron's renderer shows nothing in this case either; the core renews the id.
- **`accounts-own-profile-sync`** (1.4): the app renames the account and uploads picture A. The headless other
  device sees both. That device then renames the account again and uploads picture B, and the app follows both
  (the auth store and the users store, and the avatar version).
- **`accounts-revoked-community`** (1.5): the app is in Design Lab. Its central link runs through a proxy, which
  the test cuts. Another device then signs the app's device out. The community drops the app within 120 s
  (the stack heartbeats every 30 s; the community's default is 60 s) and refuses it for 5 s. When the proxy is
  restored, the app shows "You were signed out on this device. Sign in again to keep using it here."
- **`accounts-community-cert`** (1.9 and 4.6): an **unlisted** throwaway community named `si-<hex>`, with the
  description "test: certificate mismatch". It runs from the stack's `community_server` on its own loopback
  address in 127.0.0.100–249, with its data under `scratch/selftest-community-<tag>`. The test stops it and
  removes that directory even when it fails. Steps:
  1. Its owner, a throwaway, joins it with `connect` and makes an invite (`invite-create`, one hour).
  2. The owner DMs the app's throwaway account the link.
  3. **4.6:** the app presses the card's Join (`invite-card-join:<code>`). It joins with no prompt, and the card
     shows Open. The app then leaves, and the card shows Join again.
  4. The test restarts the community with a new certificate and the wrong community secret. Central refuses
     its heartbeats and keeps the old fingerprint, so central needs no restart and no config change.
  5. **1.9:** the card's Join opens "Certificate changed" with the endpoint and the **new** fingerprint.
     Cancel does not join. Join again, then Trust: the join runs again by itself (`redeem_invite_retrying`)
     and joins, and `cert_pins.json` pins the new certificate.

  Each run leaves one community row and one invite at central; the invite lapses after an hour. Count the
  rows when you report.
- **`settings-log-out-voice`** (1.8): a throwaway account sets up E2EE and joins Design Lab's Crit Room on the
  test's null sink. A headless throwaway peer is in the same room. Account's Log Out shows the sign-in page,
  our voice session is gone, and the peer sees us leave. A cleanup run then takes the account out of Design
  Lab.
- **`voice-log-out-stream`** (1.8): perf3 is in Lounge and goes live on the software encoder, streaming the
  fake portal's test pattern (the `parent_golive` rig of `voice-golive-software`). perf4 sees the stream. Then
  Settings → Account → Log Out (`account-log-out`): the sign-in page shows, our stream is idle and the session
  is gone. perf4 sees the stream end and us leave Lounge. Only this run's own profile device is signed out.

## Still to do in this step

- Run the six tests above, fix what fails, then run the final checks.
- Update PARITY rows 1.4, 1.5, 1.8, 1.9 and 4.6 (Status and Evidence cells), and turn this file into what is
  left.

## Set aside for a later step (not on this branch)

- **The harness probe's missing insets.** Fix: the probe canvas in `decibell-harness/src/probes.rs` gets
  `.absolute().top_0().left_0().size_full()`. A debug build before the fix passed every probe-clicking test
  checked (`shell-navigate`, `settings-open`, `friends-flow`, `servers-browse-join`, `channel-create-delete`,
  `voice-join`, `status-custom`). The "after" run hasn't been done. A copy of the patch is in
  `~/.cache/decibell-dev/scratch/r2-signin/side-items/`.
- **Tab selecting a field's text.** In Chromium (real key events):
  - Tab or Shift+Tab into an `<input>` selects all of it, password fields included, even after the caret was
    moved.
  - A `<textarea>` keeps its earlier selection.
  - A click puts the caret where you click.
  - A `focus()` call from script restores the earlier selection.

  Plan: a thread-local `KEYBOARD_FOCUS: Cell<Option<FocusId>>`, set by a `decibell-text` helper that wraps
  `focus_next` / `focus_prev`, and only when the focus moves. Call the helper from `decibell-ui`'s
  `focus_navigation` and from `modal.rs`'s `trap_tab`. `InputState::focused` always takes the flag and selects
  all for a single-line field it names. The capture page is in the same scratch directory.
- **The certificate dialog's Cancel / Trust buttons against Electron's**: not started.
