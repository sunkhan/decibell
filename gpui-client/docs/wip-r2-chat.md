# Round 2 of the chat parity work (`wip/r2-chat`): what is left

Slice A (rows 5.4, 6.1–6.5, 6.15) is finished: every row is `done` except 6.4, `needs owner` for one real
KLIPY search (the key's quota). Its tests and results are in those rows of `PARITY.md`. Slice B is everything
below; it is not started.

## Learned in slice A (for whoever goes on)

- **A test that holds a strong `Entity<MessageList>` across a channel switch keeps the old list alive**, and
  the list saves its scroll position in its slice only when it is released (`MessageList::leave`, on
  release). The return visit then lands at the bottom. Keep a `WeakEntity` (or drop the handle) before
  switching away (`chat-pane-live`).
- **Probes keep the last bounds they saw.** A probe read right after the layout changed (the member list
  coming in narrows the chat, a menu drawn again) is stale. Notify the view, wait one frame, then read the
  probe (`search-ui`'s calendar, `chat-pane-live`'s Retry).
- **The root view takes the focus that a blurred field lets go** (`decibell-app/src/root.rs`,
  `on_focus_lost`), where the renderer's focus goes to `body`. A rule like "nothing is focused" must read
  "no text field is focused" (`decibell_text::input::text_field_focused`). GPUI's `observe_keystrokes`
  still sees a key an *action* handled; only a raw key handler that stops propagation (modals, popovers,
  `Select`) hides it (`finish_dispatch_key_event`).
- **`suppress_embeds` in a test:** a row injected right after another from the same sender is grouped
  under it. Compare it with an unsuppressed twin injected beside it, not with the first row.
- **The emoji picker's search puts 👨‍🚀 before 🚀 for "rocket".** Pick by the emoji, not by the first
  result (`selftests/more.rs`, `pick_by_search`).
- **#vault's key fills are slow on the stack by design**: the filler walks every viewer without the key in
  uid order, one identity lookup each at central's 4 / s, and Daily Gaming has ~300 seeded members with no
  keys, so a newcomer (the highest uid) gets its blob after ~75 s (`composer-vault-newcomer` waits 200 s;
  run it with `DECIBELL_SELFTEST_TIMEOUT=600`). Each run registers a throwaway account (`nc…`), which
  leaves Daily Gaming at the end; its leaving owes a rotation, and the test waits for the new epoch to
  reach perf4 and perf5. If a run is killed midway, check `channel_key_rotations` and the newest epoch's
  `channel_key_blobs` in `~/.cache/decibell-dev/run/communities/gaming/community.db` (`sqlite3 -readonly`):
  the next app signed in as perf3 rotates, and the first `composer-vault` after that may time out once
  while perf4's blob is on its way.
- **A member who joins never re-fetches keys by itself.** After a fill the community notifies no one, so
  the new member's rows stay sealed until it loads the channel's history again; the newcomer waits for its
  blob before it opens the history. Electron runs the same core.
- The first runs of `composer-code-panel` and `chat-code-block` after the build timed out once each
  opening #off-topic ("waiting for #off-topic and its composer"), then passed four times: not explained.

## Slice B: rows 6.6–6.12, 6.16, the viewer captures

- **6.6 Attachments**
  - The 413 / 507 on the in-flight row as UI. For the 413, attach a sparse file over the community's
    limit: it is refused at init, before any bytes go.
  - Wayland image paste (GPUI patch 0050). Try a helper process that owns the selection only if it
    saves the owner's clipboard first and puts it back after (see `decibell-app/src/copy_image.rs`'s
    `Kept`: Klipper first, then `wl-copy`). Otherwise the owner checks it, with the steps.
- **6.7 Media playback** (`docs/media-design.md` §8; its "uploads record no probe" item was fixed in
  round 1, so update the doc)
  - F-key fullscreen with a resting pointer must show the controls.
  - 4:2:2 / 4:4:4 must play in software (swscale to 4:2:0), as Chromium plays them.
  - The download button beside a card, clicked.
  - Volume / mute persistence, and "Paused at m:ss" resuming.
  - Seven-theme captures of the cards: a `decibell_video::Still` filled from a fixture frame.
  - Then the owner's listening test.
- **6.8 Image viewer**
  - Save (Ctrl+S / the button) writes the file.
  - Rotate (R).
  - The minimap's presses.
  - Wheel zoom toward the pointer.
  - Home / End / + / − / 0.
  - Open in browser.
  - The gallery is exactly the clicked message's pictures (`content-viewer` asserts only ≥ 2).
  - The fly-in / out ends idle.
  - The seven-theme comparison of `image-viewer` / `image-viewer-zoomed` with their Electron twins
    (`tools/electron-captures/run.sh`, `pairs.mjs`, `decibell-capture` with the `capture` feature).
- **6.9 Transfers**
  - The Uploads tab: pause / resume a row, Go to message.
  - The risky-file confirm, Cancel, Retry, Clear, the "Deleted" row and the row menu (one fixture test).
  - A live encrypted download from #vault by another account than the uploader: the bytes decrypted
    (5.4 proves the second account holds the uploader's file key, by fingerprint, and `media-sealed`
    decrypts with it; no headless step downloads a file yet).
  - The speed cap seen live.
- **6.10 Edit / delete**
  - A Manage Messages delete. carol (uid 3) has the Moderator role, `MANAGE_MESSAGES` = bit 6. bob
    (uid 2) is Admin, alice (uid 1) the owner, perf* are Members without bit 6. Never try1 / try2 (the
    owner's trial accounts).
  - The other member's message comes from a headless peer (`Peer` in `selftests/media.rs`).
  - Without the permission there is no trash: run as perf2 on carol's message.
  - A refused delete restores the row.
- **6.11 Replies**
  - A jump to a parent not loaded.
  - The name opens the profile.
  - The deleted-parent line isn't clickable.
  - The reply-to-you rail (channels only). It needs a headless `send-reply <channel> <id> <text>`;
    `actions::chat::send_message` already takes `reply_to`.
  - The rail on the message being answered.
  - Escape cancels.
- **6.12 Send pacing**: the watchdog waits for a reconnect before it asks.
- **6.16 Time format**: Settings → Appearance's 12 / 24 h survives a restart (two phases on one
  profile, as `emoji-frequent` / `header-members-toggle` do).

New quirk rows take numbers 59–64 (none used in slice A). Edit only the Status and Evidence cells of PARITY
rows, and keep any literal `|` out of a cell.
