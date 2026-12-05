# Audit 2, part A: §1 Accounts, §2 People, §3 DMs and calls, §4 Communities

Auditor A, 2026-12-03. Tree: `gpui-client` at `7c2ed173` (product code identical to `52052311`, the frozen
self-test build `.worktrees/land/gpui-client/target-nolto/release/decibell`). Reports only: nothing fixed,
nothing built. Every claim cites `file:line` or a self-test's output. Paths: `decibell-*/…` are under
`gpui-client/crates/`; `crates/…` (the shared core), `src/…` (servers), `electron-client/…` and `tools/…` are from
the repository root; `vendor/gpui-src/…` is `gpui-client/vendor/gpui-src/` (the patched GPUI); `docs/…` is
`gpui-client/docs/`.

## Summary

**20 findings** (ids A-1 to A-20).

| kind | S1 | S2 | S3 | S4 | total |
|---|---|---|---|---|---|
| bug | 1 | 5 | 3 | 3 | 12 |
| missing | | | 1 | | 1 |
| differs | | | 1 | | 1 |
| untested | | | 5 | | 5 |
| question | | | 1 | | 1 |
| **total** | **1** | **5** | **11** | **3** | **20** |

Rows after this audit: **19 done, 1 needs owner (2.4), 16 partial** (Linux; PARITY's Windows cells untouched).
Every self-test run passed once the desktop was unlocked (below); every gap listed is one the tests don't reach.

**The ten that matter most**

1. **A-20 (S1)** Every silent resume of central's link re-runs auto-rejoin on communities that are already
   connected: the core tears each one down and reconnects, which takes the user out of voice and ends their
   stream, with nothing re-joining. A central restart cuts everyone in voice. Read in code end to end; not
   reproduced (no test is in a community across a central cut).
2. **A-6 (S2)** The owner's bounded image cache frees GPU atlas tiles that cached panes keep replaying: views
   evict by content hash pictures other panes draw (our avatar 10 s after saving it, the server's picture when
   Server Settings closes), and over budget the LRU picks on-screen pictures of panes that didn't re-render.
   Blank or wrong pictures until the pane redraws; an endless decode loop if one view's pictures exceed 24 MiB.
3. **A-1 (S2)** Log out while "Connection lost. Reconnecting..." shows, sign in again: the banner never goes and
   DM history refuses to load until a later drop and resume of central's link, or a restart.
4. **A-13 (S2)** A community unreachable at sign-in (restarting, network not up, changed certificate) is tried
   once; its tile stays an inert "Connecting…" for the session and Browse hides it.
5. **A-15 (S2)** The server bar doesn't scroll: from 5 communities in an 800 px window the last tiles and Browse
   are off-screen and unreachable.
6. **A-16 (S2)** The owner is offered "Leave Server"; the community refuses and the owner loses the tile until the
   next sign-in (quirk #38, still open).
7. **A-5 (S3)** Central's certificate changing while signed in never raises the re-trust prompt: the reconnect
   loop retries every 30 s forever behind the banner.
8. **A-9 (S3)** A DM edit the core can't send (central down, encryption refusing) is silently lost.
9. **A-11 (S3)** A pinned peer whose keys vanished is shown as "haven't set up encryption" while every send to
   them is refused.
10. **A-2 (S3, question)** The redesigned toasts sit 158 px down over dialogs and swallow the first click (the
    20 s "New sign-in" toast covers the "Change password" link it recommends).

**Self-tests run** (all through `tools/selftest.sh --bin` on the frozen build, batched, shared queue):

- **PASS (96):** `auth-typed`, `auth-idle`, `auth-cert-retrust`, `accounts-resume`, `accounts-signed-out-restart`,
  `accounts-device-limit`, `accounts-copied-install`, `accounts-own-profile-sync`, `accounts-revoked-community`,
  `accounts-community-cert`, `accounts-second-device`, `settings-devices-signout`, `settings-devices-sign-out-all`,
  `settings-new-sign-in-toast`, `settings-password`, `settings-password-wrong`, `settings-rename`,
  `settings-rename-refusals`, `settings-log-out`, `settings-log-out-voice`, `voice-log-out-stream`, `shell-signin`,
  `shell-signout`, `shell-no-keyring`, `keyring-label`, `shell-members`, `shell-navigate`, `shell-idle`,
  `deep-link-arg`, `avatar-editor`, `avatar-file-chooser`, `picture-editor`, `profile-popup`, `people-popout-stream`,
  `people-profile`, `people-status`, `status-custom`, `join-status-picker`, `people-interest`, `people-friends`,
  `friends-flow`, `friends-page`, `search-nickname`, `user-menu-moderation`, `members-nickname`,
  `people-voice-nickname`, `dm-open-history`, `dm-send-receive`, `dm-read-sync`, `dm-read-rules`, `dm-list-order`,
  `dm-quick-send`, `dm-delete-edit`, `settings-privacy-dms`, `dm-friends-only`, `dm-e2ee`, `settings-e2ee`,
  `dm-e2ee-keys`, `call-ring`, `attention`, `call-out`, `call-timeout`, `call-elsewhere`, `call-voice-exclusive`,
  `call-share`, `kit-toast`, `servers-browse-join`, `servers-join-link`, `servers-join-manual`,
  `membership-added-live`, `servers-leave-rejoin`, `server-owner-leave`, `server-picture-live`,
  `invite-manage-live`, `invite-friends-live`, `content-invite`, `welcome-banner`, `welcome-gating`, `servers-idle`,
  `server-settings-open`, `overview-save`, `roles-edit-echo`, `members-search`, `audit-log-live`, `bans-live`,
  `server-settings-narrow`, `server-settings-idle`, `roles-reorder`, `server-settings-guard`, `overview-meta-live`,
  `server-settings-leave-shake`, `transfer-ownership-live`, `moderation-live`, `channel-settings-echo`,
  `content-images-live`, `voice-join`.
- **Invalid runs, rerun:** from 15:40 to 16:03 the owner's session was locked (`loginctl` `LockedHint=yes`,
  `org.freedesktop.ScreenSaver.GetActive` true), KWin drew no test window and every test that waits for something
  drawn timed out (`settings-devices-sign-out-all`, `settings-new-sign-in-toast`, `settings-password`,
  `settings-password-wrong`, `people-popout-stream`, `people-status`, `status-custom`, `shell-members`,
  `shell-navigate`, `shell-idle`, `servers-browse-join`: "timed out … waiting for … on screen"). I stopped my runs,
  waited for the unlock and ran them again: all passed. Not a product finding; worth knowing for the
  quiet-desktop run (a locked screen fails these tests rather than reporting INCONCLUSIVE).
- Not rerun (no change since their last pass touches them): `session-lock-away`, `idle-x11` (2.4),
  `join-dm-composer` (3.2). Unit tests were read, not run (no builds).

## Rows

### §1 Accounts, sign-in and devices

#### 1.1 Register
Holds. Sign-up form (`decibell-shell/src/auth.rs:180-239`: lower-cased as typed, Chromium's checks, central's
answer under the form) proven by `auth-typed` and `auth-idle` (both PASS today); the per-address limit is central's.

#### 1.2 Sign in
Holds. Typed sign-in, empty-form refusal, central's refusal line and the device-limit refusal are proven by
`auth-typed`, `accounts-device-limit` (PASS today). The failed-sign-in limits are central's.

#### 1.3 Stay signed in
Resume, the refused saved sign-in and the no-keyring path work and are tested (`accounts-resume`,
`accounts-signed-out-restart`, `shell-no-keyring`, `keyring-label`). A resume also reconnects every community from scratch, cutting voice and streams (A-20, row 4.3). One state the client cannot leave:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-1 | bug | S2 | Logging out while central's link is down ("Connection lost. Reconnecting..." showing) leaves the banner up for good: the next sign-in in the same run keeps showing it, and DM history then refuses to load (`load_latest` gives up when central isn't `Connected`), as does the DM echo watchdog's re-ask. Nothing ever sets the status back: `connection_restored` is emitted only by the core's reconnect loop, a password sign-in builds a new client and never emits it, and the logout reset leaves the status as it is. Electron's renderer has the same hole (`useCentralConnectionStatus.ts`), so it is inherited, not a port slip. No test covers it. | `decibell-model/src/stores/connections.rs:78-85` (reset keeps `central`); `decibell-model/src/events/connection.rs:11-21` (the only writers); `crates/decibell-core/src/net/central.rs:236-238,326` (lost / restored only in `start_reconnect`); `crates/decibell-core/src/api/auth.rs:62-94` (password sign-in: a fresh `CentralClient::connect`), `:444` (sign-out takes the client, aborting the loop); `decibell-model/src/actions/dm.rs:39-41,75` | S | **Fixed: gpui-client A-1, A-4: a sign-out clears the reconnect banner; an offline Log Out says the device stays listed**

#### 1.4 Several devices
Holds. Eight devices, the ninth refused, the "Can't reconnect" toast, a copied install renewing its id, and another
device's changes reaching the app: `accounts-device-limit`, `accounts-copied-install`, `accounts-own-profile-sync`,
`accounts-second-device` (all PASS today).

#### 1.5 Device list
Works and is tested (`settings-devices-signout`, `settings-devices-sign-out-all`, `settings-new-sign-in-toast`,
`accounts-revoked-community`). Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-2 | question | S3 | The redesigned toasts (owner, `844df37e`) sit at a fixed 158 px from the window's top whatever is under them, are drawn above every dialog and swallow clicks (`occlude`). The "New sign-in to your account" warning lasts 20 s and lands on Settings → Account's "Change password" link, the action it recommends; in a short window (800 × 600) the band 158 px down also lies across the top of a centred dialog (the certificate prompt, the passphrase dialog; HANDOFF: the "Encryption unlocked" toast over the Go Live dialog's ✕). Title-only toasts have no ✕ and no keyboard way to dismiss (a click anywhere on them). Electron put them 24 px from the top, under its modals' z-index. Owner's design: is covering dialog controls intended? | `decibell-ui/src/toast.rs:199,237` (offset), `:322` (`occlude`), `:333-337` (compact: click only), `decibell-ui/src/layer.rs:33` (`TOAST_PRIORITY` 1000); `decibell-model/src/events/misc.rs:48` (20 s); `electron-client/src/components/ToastStack.tsx:96` (`top-6 z-[90]`) | S | **Built (owner decision a1):** toasts centre on the middle view 14 px under its header (above dialogs, accepted by owner for 5 s); "New sign-in" is now a dismissible `Banner::notice` (`sign-in-banner`, `settings-new-sign-in-banner`).
| A-3 | bug | S4 | "Sign out this device?" whose device left the list while the dialog was open (signed out from elsewhere, the list reloaded) reads " will be signed out and need your password…" with no name; Confirm then signs out an id that no longer exists. | `decibell-settings/src/tabs/devices.rs:321-331` (`named` empty when the id isn't listed) | S | **Fixed: gpui-client A-3: a sign-out confirmation for a device gone meanwhile closes and says so**

#### 1.6 Change password
Holds. Typed change, the length / match / same-password checks before sending, central's "Wrong password.", the
other device signed out with its notice: `settings-password`, `settings-password-wrong`; checks in
`decibell-model/src/live/devices.rs:97-112`. (A-2's toast covers this dialog's entry link.)

#### 1.7 Change username
Holds. `settings-rename` and `settings-rename-refusals` cover the same-name check, the 32-character cap, taken name,
two a day, the community and a watcher following, the old name still signing in.

#### 1.8 Log out
Works and is tested in a call, in voice and while streaming (`settings-log-out`, `settings-log-out-voice`,
`voice-log-out-stream`, `shell-signout`). Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-4 | bug | S3 | Log Out while central is unreachable can't ask central to forget the device: the ask times out after 3 s and is only logged, nothing retries it. The local sign-in is cleared, but the device row stays at central, so the account's other devices keep listing it as signed in (until someone signs it out by hand or the 90-day sweep). FEATURES: "Asks central to forget this device". Shared core; Electron the same. | `crates/decibell-core/src/api/devices.rs:159-174`; `crates/decibell-core/src/api/auth.rs:247-255` | M | **Fixed: gpui-client A-1, A-4: a sign-out clears the reconnect banner; an offline Log Out says the device stays listed** (the device still stays listed until another device signs it out or 90 days pass: whether to keep a single-use token to finish such a logout later is the owner's question)
| (A-1) | | | Logging out during a reconnect leaves the banner and blocks DMs after the next sign-in (row 1.3). | | |

#### 1.9 Certificate pinning
The sign-in prompt and the community join prompt work and are tested (`auth-cert-retrust`, `accounts-community-cert`).
One path has no prompt:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-5 | missing | S3 | If central's certificate changes while the app is signed in, the core's reconnect loop fails the handshake and retries every ≤ 30 s forever behind "Connection lost. Reconnecting...": no "Certificate changed" prompt, no error. The user only sees the prompt after Log Out and a typed sign-in (and the banner then stays, A-1). FEATURES 1.9: "A mismatch opens a re-trust dialog instead of connecting". Shared core; Electron the same. | `crates/decibell-core/src/net/central.rs:250-333` (`Connection::connect` error → `log::warn` → next attempt); `crates/decibell-core/src/net/connection.rs:304-316` (back-off capped at 30 s) | M | **Fixed: gpui-client A-5: central's changed certificate while signed in stops the reconnect and opens the re-trust prompt** **Core half unit-tested: core: a unit test of A-5's core half (central's loop stops on a changed certificate, keeps trying a server that is down)**

### §2 People: profiles, presence, friends

#### 2.1 Profile picture
The editor, the file chooser, upload / change / remove and the second client seeing each version work
(`avatar-editor`, `avatar-file-chooser`, `picture-editor`). The bounded image cache the owner added on 2026-11-30
(`e2fd1b3a`) is only unit-tested in isolation, and its interaction with GPUI's cached panes is wrong:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-6 | bug | S2 | The shared image cache frees GPU tiles that cached panes still draw. (a) It keys entries on the image's content hash, and three views evict "their" copy when they let go of it: Settings → Account 10 s after a picture is saved and when Settings closes, Server Settings → Overview when it closes or the version changes, the profile popout when it closes. Those bytes are the very picture other panes draw (our avatar in the user panel, member list and messages; the server's tile in the server bar), so their entry and its atlas tile go. (b) Recency is refreshed only by `load`, which runs only when a view re-renders; GPUI replays a cached pane's last paint without calling it, so once the 24 MiB budget is crossed (≈ 96 avatars of 256 × 256, or ≈ 23 server pictures of 880 × 302) the least recently *loaded* entries go first, and those are on-screen images in panes that happened not to re-render. In both cases `cx.drop_image` frees the tile, the pane keeps replaying a sprite that points at it, and the atlas hands the region to the next upload: the pane shows a blank or another picture's pixels until it re-renders. (c) When the images one view draws in a frame exceed the budget, each finished decode evicts one of that frame's own images, which the next render decodes again: an endless decode-and-draw loop at rest. Not reproduced here (the stack's accounts have few pictures); the unit tests draw one view and never check a pane after an eviction. | `decibell-common/src/image_cache.rs:114-163` (recency only in `load_entry`), `:196-220` (LRU pop + deferred `drop_image`), `:224-239`, `:315-321` (evict by id); `vendor/gpui-src/crates/gpui/src/platform.rs:3575-3581` (`Image::id` = hash of the bytes); `decibell-settings/src/tabs/account.rs:80-104`; `decibell-server-settings/src/server/overview.rs:159-166,349-375`; `decibell-home/src/profile/popup.rs:110-125`; the server bar, user panel, sidebar and panes are cached views: `decibell-shell/src/main_view.rs:173,181,194,214`, `decibell-shell/src/server_pane.rs:83,212`; GPUI: `vendor/gpui-src/crates/gpui/src/view.rs:604` (cached views reused), `vendor/gpui-src/crates/gpui/src/window.rs:4655-4704` + `vendor/gpui-src/crates/gpui/src/scene.rs:309-327` (paint replayed primitive for primitive), `vendor/gpui-src/crates/gpui_wgpu/src/wgpu_atlas.rs:149-169` (a removed tile's region is deallocated for reuse) | M | **Fixed: gpui-client image cache: what a drawn element uses is never freed (audit 2: D-25, A-6, B-10, A-7)**
| A-7 | bug | S4 | A loaded avatar is drawn as a bare `img` with no loading element, so while GPUI decodes it (first show, and again after any eviction in A-6) the spot is empty, not the letter. The avatar store's module doc says the letter covers that frame. | `decibell-common/src/person.rs:219-229`; `decibell-model/src/live/presence/avatars.rs:19-25` | S | **Fixed: gpui-client image cache: what a drawn element uses is never freed (audit 2: D-25, A-6, B-10, A-7)**

#### 2.2 Profile popup / screen
Holds for its rules: `profile-popup`, `people-popout-stream`, `people-profile`, `dm-quick-send`. The popout's poster
copy is one of the evictions in A-6.

#### 2.3 Status
Holds. `people-status` (each status as a watcher sees it, Invisible offline in the roster and not callable),
`call-ring` / `attention` (DND silences ring and flash).

#### 2.4 Auto-away
Needs the owner (KDE Wayland idle, GNOME, sleep/wake), as PARITY says; the lock path and X11 are tested
(`session-lock-away`, `idle-x11`, not rerun in this audit: they don't touch the owner's commits).

#### 2.5 Custom status message
Holds. `people-status`, `status-custom`, `join-status-picker`: the 128-code-point cut as typed
(`decibell-home/src/status.rs:147-151`), counter, edit, clear, hidden while invisible, clear-after.

#### 2.6 Presence delivery
The interest set, deltas and release are tested (`people-interest`). One rule is unproven:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-8 | untested | S3 | After central's link drops, every status is marked stale (`mark_disconnected`) and only comes back when the core re-sends the watch set at the next sign-in. No self-test checks that the dots come back after a reconnect (`accounts-resume` checks a DM only). | `decibell-model/src/live/mod.rs:270-279`; `crates/decibell-core/src/net/central.rs:420-424`; `decibell-shell/src/device_tests.rs:540-581` | S | **Fixed: gpui-client A-8: self-test that statuses come back after central's link returns**

#### 2.7 Friends
Holds. `people-friends`, `friends-flow`, `friends-page`. The 1000-request cap is central's refusal, shown through
the same inline error (`decibell-model/src/events/friends.rs:19-23`).

#### 2.8 Server nicknames
Holds. `search-nickname`, `user-menu-moderation`, `members-nickname`, `people-voice-nickname`.

### §3 Direct messages and calls

#### 3.1 Persistent DMs
History paging, unread counts, read sync across devices, list order and previews are tested (`dm-open-history`,
`dm-send-receive`, `dm-read-sync`, `dm-read-rules`, `dm-list-order`). A-1 (row 1.3) also stops this row: after a
logout during a reconnect, `load_latest` refuses to ask for history. Left for the owner as PARITY says: the
preview's emoji are the system font's.

#### 3.2 Send / edit / delete / reply
Sends, replies, the faded bubble, edits, deletes and central's refusals are tested (`dm-send-receive`,
`join-dm-composer`, `dm-delete-edit`). Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-9 | bug | S3 | An edit the core can't send is dropped without a word: the inline editor closes, the message keeps its old text and the new text is gone. It happens with central's link down, and with encryption locked or a pinned peer's keys missing (the core seals edits like sends and refuses them). A send in the same states shows the error under the composer and puts the text back. Electron the same (`DmChatPanel.tsx:236`). | `decibell-model/src/actions/dm.rs:446-459` (only `log::error!`); `crates/decibell-core/src/api/dm.rs:183-195` | S | **Fixed: gpui-client A-9: an edit that can't go out keeps the editor open with the text and says why** (the channel edit did the same and is fixed with it)
| A-10 | untested | S3 | The 30 s echo watchdog (no echo, no refusal: withdraw and give the text back) has no end-to-end run; PARITY says so too. Unit-level only. | `decibell-model/src/actions/dm.rs:396-444` | M | **Fixed: gpui-client A-10, A-14, A-17: the echo watchdog, a refused auto-rejoin and roster paging run end to end; the bar's self-test** (`dm-echo-watchdog`)

#### 3.3 Friends-only DMs
Holds. `settings-privacy-dms`, `dm-friends-only` (the bubble withdrawn with central's words, a call refused).

#### 3.4 End-to-end encryption
The set-up nudge, unlock, change passphrase, reset, a peer's reset, a locked device and a pinned peer without
keys refusing to send are tested (`dm-e2ee`, `settings-e2ee`, `dm-e2ee-keys`). Needs the owner for the Windows
keyring. Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-11 | bug | S3 | For a pinned peer whose keys are gone from central, the strip under the header says "Messages with X aren't encrypted yet, they haven't set up encryption." and the chip says "Unencrypted", while every send to them is refused ("X's encryption keys are missing from the server; refusing to send unencrypted."). The notice ignores the `pinned` flag the core reports. Electron the same (`DmEncryptionBanner.tsx`). | `decibell-home/src/dm/banner.rs:31-39,122-124`; `decibell-home/src/e2ee.rs:22-31` (`pinned` kept, unused there); `crates/decibell-core/src/api/e2ee.rs:136-149`; `crates/decibell-core/src/e2ee/session.rs:533-538` | S | **Fixed: gpui-client A-11: a pinned peer whose keys are gone is named so, never "Unencrypted"**
| (A-9) | | | Edits refused by encryption are lost silently (row 3.2). | | |
| (A-2) | | | The "Encryption unlocked" success toast lands over whatever dialog is open (row 1.5). | | |

#### 3.5 Unread-DM tiles
Holds. `dm-send-receive` (the tile, its click), `dm-read-rules` (stays while not being read).

#### 3.6 Voice calls
Every single-machine state is tested (`call-ring`, `call-out`, `call-timeout`, `call-elsewhere`,
`call-voice-exclusive`, `attention`); the signal handling matches the renderer's `useCallEvents.ts` case by case
(`decibell-model/src/events/calls.rs:19-176`). Needs the owner: a call between two machines on different networks,
listening, and a refusal to verify the peer's key (fail closed) which no test can produce.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-18 | bug | S4 | A caller who gives up in the moment between the callee's Accept and the ACCEPT reaching them sends CANCEL (they are still "outgoing"); the callee is already "connecting", which CANCEL ignores, so the callee punches for the full 10 s and ends with "Couldn't connect" and a network explanation instead of "Call ended". Electron the same. | `decibell-model/src/events/calls.rs:103-109` (CANCEL only while incoming), `decibell-model/src/actions/calls.rs:408-412` (the caller's kind by status); `crates/decibell-core/src/api/call.rs:50` (10 s punch) | S | **Fixed: gpui-client A-18: a CANCEL racing the callee's Accept ends the call at once**

#### 3.7 Screen share in calls
`call-share` covers watching, tiles, theater, fullscreen, the mini-player and the sharer stopping. Needs the owner
for a real share between machines. Finding:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-12 | untested | S3 | The owner's right-click menu on a focused call stream (`18ec7a53`: Mute / volume / "Duck when others speak" / "Stop watching") and the dock's volume now driving `VoiceUi::stream_gain` have no self-test: no test reads any `stream-menu:*` probe, in a call or in a channel. | `decibell-voice/src/calls.rs:745-760,806-813`; `decibell-voice/src/menus.rs:764-960`; `decibell-voice/src/state.rs:137-153` | M **Fixed: Self-tests: the stream menu, the fullscreen bar and a call's stream menu, by clicks and by keys (audit 2, D-5 / A-12, D-7)** (`call-stream-menu`: the call's stream menu, Mute stream, the dock's volume driving the same gain, the keyboard way in, Stop watching) |

### §4 Communities

#### 4.1 Self-hosting
Holds for the client's half: TLS chat (`shell-signin`), the attachment HTTPS port (`content-images-live`) and the
UDP relay (`voice-join`), all PASS today. The server half is the community e2e harness's.

#### 4.2 Joining
Directory, links, codes, manual host and port, bad links and refusals are tested (`servers-browse-join`,
`servers-join-link`, `servers-join-manual`, `deep-link-arg`). Note kept from PARITY: an unlisted community joined
by host and port stays under its provisional `host:port` id until the next sign-in (the core's re-key; Electron
the same).

#### 4.3 Memberships
`shell-signin` (auto-rejoin) and `membership-added-live` pass. Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-20 | bug | S1 | Every central sign-in, the silent resume after any drop of central's link included, tears down and reopens the connection to every community the account is in, live ones too: central sends the memberships with each LoginRes (resume too), the core's auto-rejoin calls `connect_with_invite` for each, and that disconnects the existing client before connecting again. The community then drops the old session, which takes the user out of the voice channel and ends their stream (`SessionManager::leave`); nothing re-joins voice on the new session (no path in the core's auth handler nor in the model's `community_auth_responded`), and the new session authenticates with the resume's new token, so the running voice engine's UDP key no longer matches. So a central restart or a network blip on central's link alone cuts everyone in voice out of their channel without telling them. Chain read in code, link by link; not reproduced (no self-test is in voice or in a community across a central cut: `accounts-resume` uses fresh accounts with no memberships). What the UI shows afterwards wasn't traced (row 7.x). Shared core; Electron the same. | `crates/decibell-core/src/net/central.rs:347-352` (new token), `:455-495` (auto-rejoin on every successful LoginRes); `crates/decibell-core/src/api/servers.rs:540-548` (existing client torn down); `crates/decibell-core/src/net/community.rs:351-364`; `src/server/main.cpp:677-686` (resume answers with the memberships), `:2283-2286`; `src/community/main.cpp:5046-5106` (a leaving session leaves voice and its stream); `crates/decibell-core/src/net/community.rs:499-590` and `decibell-model/src/events/servers.rs:76-175` (no voice re-join); `decibell-shell/src/device_tests.rs:513-543` (the resume test's accounts have no communities) | M | **Fixed: gpui-client A-20: a central resume keeps every community session (voice, streams, calls carry on)** **The review's V-1 (a reconnect refused for its token dropped the membership) fixed: core + gpui-client V-1, V-3: a reconnect refused for its token keeps the membership; a join's replaced loop never touches the new session; the switch unit-tested: core: a unit test of A-20's switch (a sign-in keeps a live community, hands it the token, connects only the missing one)**
| A-13 | bug | S2 | A community that can't be reached at sign-in (restarting, network not up yet, or presenting a changed certificate) is never connected for the rest of the session: the core's auto-rejoin tries once and only logs the failure, the tile stays the inert, half-transparent "Connecting…" one (no click, no error, no certificate prompt), and Browse hides it because it is "joining". Only a central reconnect, Log out or a restart tries again. A community that drops *after* connecting does retry (its own loop). Shared core; Electron the same. | `crates/decibell-core/src/net/central.rs:483-495` (one attempt, `log::info!`); `crates/decibell-core/src/api/servers.rs:525-558`; `crates/decibell-core/src/net/community.rs:198-206` (no retry before the first success); `decibell-model/src/events/servers.rs:59-62` (pending set); `decibell-shell/src/server_bar.rs:305-321` (pending tiles inert); `decibell-servers/src/browse.rs:288-302` (pending hidden from Browse) | M | **Fixed: gpui-client A-13: a community the core can't reach retries, keeps its tile and says why; a changed certificate asks**
| A-14 | untested | S3 | The refused auto-rejoin (kicked or banned while away: pending tile dropped, "Membership revoked", the membership dropped at central) runs only in router unit tests; the stack can't produce it (PARITY says so). | `decibell-model/src/events/servers.rs:76-91`; `decibell-model/src/events/tests.rs` | M | **Fixed: gpui-client A-10, A-14, A-17: the echo watchdog, a refused auto-rejoin and roster paging run end to end; the bar's self-test** (`accounts-rejoin-refused`: the stack can't lose a community's notice to central by itself, so the ban is written into the test's own stopped community the way the community writes one)

#### 4.4 Server bar
Tiles, pending tiles, Home, Browse and the unread-DM tiles work for a few communities (`shell-signin`,
`shell-navigate`, `servers-browse-join`). Findings:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-15 | bug | S2 | The bar neither scrolls nor wraps: tiles are a fixed 128 px and the Browse button comes after them, so from 5 communities in an 800 px window (9 at 1280 px, fewer with unread-DM tiles) the last tiles and Browse fall past the window's right edge, where nothing can reach them. Electron the same (`ServerBar.tsx:314`, `flex flex-1` without overflow). | `decibell-shell/src/server_bar.rs:244-257` (row: `flex_1 min_w_0`, no overflow handling), `:455-460` (tile `flex_none`, 128 px), `:120-129` (Browse square `flex_none`) | M | **Fixed: gpui-client A-15, A-19: the server bar scrolls between pinned Home and Browse; the bar and the DM list take the keyboard** (`shell-bar-overflow`)
| A-19 | differs | S3 | Keyboard: the server bar and the DM list take no focus. Server tiles, Home, Browse, the unread-DM tiles and the DM list's rows are click-only divs with no focus handle, so Tab never reaches them and Enter / Space can't open them; Electron's are `<button>`s in the tab order. (Member rows are divs in both clients.) | `decibell-shell/src/server_bar.rs:306-321` (tile: id, click, no `track_focus`), `:120-129` (Home / Browse squares); `decibell-shell/src/dm_rows.rs:150,277`; `electron-client/src/features/servers/ServerBar.tsx:70,104,239`, `electron-client/src/features/channels/ConversationSidebar.tsx:143` | M | **Fixed: gpui-client A-15, A-19: the server bar scrolls between pinned Home and Browse; the bar and the DM list take the keyboard** (`shell-bar-overflow`)
| (A-6) | | | Server pictures are drawn through the shared image cache: Server Settings → Overview closing evicts the very picture the bar draws; over budget, the bar's pictures are first to go (row 2.1). | | |

#### 4.5 Server picture
Upload through the editor, the second session seeing it, removal: `picture-editor`, `server-picture-live`. A-6
applies (Overview's release evicts the bar's picture).

#### 4.6 Invites
Holds. `invite-manage-live`, `invite-friends-live`, `servers-join-link`, `content-invite`, `accounts-community-cert`
(the card's Join, its certificate prompt and the retry). The lookup memo is bounded (300 codes,
`decibell-model/src/stores/invites.rs:43-99`).

#### 4.7 Welcome banner
Holds. `welcome-banner`, `welcome-gating`; the turning ring is quirk #37 (present-only, measured by the test).

#### 4.8 Leave
Leaving and re-joining are tested (`servers-browse-join`, `servers-join-link`, `servers-leave-rejoin`,
`server-owner-leave`). Needs the owner for the second-device race (a server change). Finding:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-16 | bug | S2 | The server menu still offers the owner "Leave Server"; confirming drops the tile and the server view at once, the community refuses, and the owner keeps a connected session with no tile until the next sign-in. Recorded as mirrored Electron behaviour (quirk #38) with the question to the owner still open; with Electron abandoned there is nothing left to mirror, and FEATURES says the owner can't leave. | `docs/electron-quirks.md` #38; `decibell-shell/src/channels.rs:1200` (offered unconditionally), `decibell-shell/src/overlays.rs:161-219` (`LeaveServerOverlay`) | S | **Fixed: gpui-client A-16: the owner isn't offered Leave; a leave settles on the community's answer** **Its owner check made a real test: gpui-client: A-16's owner check is a real test (a stand-in records what is sent)**

#### 4.9 Server settings
Holds for every rule PARITY lists (`server-settings-open`, `overview-save`, `roles-edit-echo`, `members-search`,
`audit-log-live`, `bans-live`, `server-settings-narrow`, `server-settings-idle`, `roles-reorder`,
`server-settings-guard`, `overview-meta-live`, `server-settings-leave-shake`). The Overview tab's picture is part of
A-6.

#### 4.10 Transfer ownership
Holds. `transfer-ownership-live`.

#### 4.11 Moderation
Holds. `moderation-live`, `bans-live`, `user-menu-moderation`, `channel-settings-echo` (slowmode), `audit-log-live`;
voice moderation is row 7.8's.

#### 4.12 Member list
Online / Offline as the server counts them, deltas, the member menu: `shell-members`, `shell-navigate`,
`profile-popup`. Finding:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| A-17 | untested | S3 | Paging past the first page never runs end to end: the stack's largest roster (Daily Gaming, 303 members) fits the first page of 500, so "Load more", the next-page request near the end and windowing across pages run only in unit tests. | `decibell-model/src/stores/roster_order.rs:14-15` (500, then 200), `decibell-shell/src/members.rs:32-35`; `tools/dev/local-stack.sh status` (303 members) | M | **Fixed: gpui-client A-10, A-14, A-17: the echo watchdog, a refused auto-rejoin and roster paging run end to end; the bar's self-test** (`shell-members-pages`, a test-only page size)

