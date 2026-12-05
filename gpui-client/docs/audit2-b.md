# Audit 2, part B: §5 Channels, roles and permissions and §6 Text chat

Auditor B, 2026-12-03. Tree: `gpui-client` at `7c2ed173` (the product code as at `52052311`); self-tests run
against the frozen build `.worktrees/land/gpui-client/target-nolto/release/decibell` (head `52052311`) through
`tools/selftest.sh --bin`, in six batches, with the owner using the desktop and three other auditors sharing the
queue. Nothing was fixed or built. Paths are under `gpui-client/crates/` unless they start otherwise.

## Summary

**19 findings**, none S1 or S2: **S3 11, S4 8**. By kind: bug 6 (S3 4, S4 2), untested 8 (S3 6, S4 2), differs 1
(S4), question 4 (S3 1, S4 3). The 25 rows in `PARITY.md` after this audit: **done 14** (5.1, 5.3, 5.4, 5.7, 5.8,
5.9, 6.3, 6.8, 6.10, 6.12, 6.13, 6.14, 6.15, 6.16), **needs owner 4** (6.4, 6.7, 6.9, 6.11), **partial 7** (5.2, 5.5,
5.6, 6.1, 6.2, 6.5, 6.6). No finding is a crash or data loss; the list's 0 px and flush-bottom rules held in every
run, and the owner's picture caches never take a wanted picture off the screen.

The ten that matter most:
1. **B-10** (bug, S3): the shared image cache behind the rows' avatars and the server bar evicts pictures that are on
   screen once more than 24 MiB / 400 are drawn, and then decodes and flickers in a loop that never rests.
2. **B-2** (bug, S3): a channel deleted (or hidden) while its settings are open leaves an invisible modal that Escape
   can't close and that switches type-to-focus off.
3. **B-4** (question, S3): after an encrypted channel's epoch rotates, online members who weren't in the creator's
   first publish can't read new messages until the filler's walk reaches them; it made `composer-vault` fail once.
4. **B-8** (untested, S3): no self-test asserts any row's height or top; "at Electron's heights" rests on an offline
   script from before the theme and font changes.
5. **B-15** (bug, S3): the "two decodes at a time" cap of `e2fd1b3a` doesn't hold while scrolling (cancelled decodes run on).
6. **B-16** (bug, S3): network pictures are decoded with the image crate's default 512 MiB allocation limit and no
   dimension cap.
7. **B-17** (untested, S3): `content-cache-bound` can't observe the new 4 MiB idle tier (it holds the list alive) and
   bounds the caches at twice their budgets.
8. **B-9** (untested, S3): the 0 px / flush-bottom rule is self-tested in the default theme at text size 1 only.
9. **B-7** (untested, S3): "Members with this role can manage each other" has no self-test.
10. **B-5** (untested, S3): what the client does when the retention sweep runs (rows leaving, tombstones) is only unit-tested.

Two things to know about the runs: from about 15:40 to 16:15 the desktop session was locked (`loginctl` LockedHint
`yes` at 15:43 and 16:03, `no` at 16:16), and every test window that needed frames failed then (mine and the other
auditors'); I stopped my batches and ran everything not yet passed again after the unlock. Six tests failed in
that window and passed on their rerun; one (`composer-vault`) failed after it for a reason of its own (B-4) and
passed on its rerun.

What I could not check: B-10 was not reproduced (the stack has three communities); B-17's product behaviour when a
list really goes was not traced; the cause of B-4's rotation is unknown; the list in the other three themes, at
other text sizes and fractional scales was not run (no self-test does it: B-9); unit tests were cited, not run (no
builds); Windows is outside this machine. I read the code of the tests the findings rest on (`chat-history`,
`chat-rows`, `content-rows`, `content-cache-bound`, `content-gif`, `roles-edit-echo`, the channel-settings and
type-send checks); for the others I relied on their `--selftest list` descriptions and their logs.

## Self-tests run (2026-12-03, frozen build `52052311`)

96 distinct self-tests, each passed at least once; 7 failed once first. Logs:
`~/.cache/decibell-dev/scratch/audit2-b/logs{1..6}/`.

| test | result | note |
|---|---|---|
| `channel-create-delete`, `channel-reorder`, `channel-settings-echo`, `channel-settings-more`, `category-sync`, `category-sync-drop`, `roles-edit-echo`, `roles-reorder`, `server-settings-open`, `user-menu-moderation`, `input-bytes-cap` | PASS | §5, before the lock |
| `server-settings-narrow` | FAIL, then PASS | first run in the lock: "timed out after 3 s waiting for Privacy's rail label on hover" |
| `chat-history`, `chat-switch`, `chat-resize`, `chat-selection`, `chat-scroll-spec`, `chat-rows`, `chat-idle`, `chat-hover` | PASS | `chat-history`: older page, row 9963 stayed at y = 31 px; live message, row 9975 at 54 px; page mid-wheel 480 px exactly, never backwards |
| `chat-live`, `chat-pane-live` | FAIL, then PASS | first runs in the lock ("waiting for the chat pane"); `chat-live`: 40 pages, 2,000 messages, the read row moved 0 px on every page |
| `content-images-live`, `content-scroll-images`, `content-cache-bound`, `content-gif` | PASS | `content-cache-bound`: 394 picture rows in 180 s (the loop aims at 500 and stops at 180 s without asserting it); decoded peak 14,153 KB; after Home 7,896 KB decoded, 7,089 KB unwanted, encoded 8,187 KB; private 45.7 → 138.4 → 138.4 MB (B-17). `content-gif`: 24 frames in 2 s, 0 off screen, 0 minimised, restored |
| `content-viewer`, `content-viewer-tools` | FAIL, then PASS | first runs in the lock |
| `media-live`, `media-sealed` | PASS | |
| `media-idle` | FAIL, then PASS | first run in the lock: "no video card at rest in the fixture channel" |
| `composer-type-send`, `composer-burst`, `composer-refused`, `composer-echo-watchdog`, `composer-echo-reconnect`, `composer-slowmode`, `composer-draft`, `composer-edit`, `composer-reply`, `chat-replies`, `chat-delete-others`, `chat-delete-refused`, `chat-message-ui` | PASS | |
| `composer-vault` | FAIL, then PASS | first run: "the vault client … timed out after 60s waiting for Message("vault", …)": B-4 |
| `composer-vault-newcomer` | PASS | key sealed to the newcomer 76 s after it joined; after it left, epoch 24 → 25 reached perf4 and perf5 in 1 s |
| `search-live`, `search-encrypted`, `search-ui`, `search-jump`, `search-narrow`, `search-supersede`, `search-refused`, `search-paging`, `search-has`, `search-nothing-stored`, `search-idle`, `search-paging-fixture`, `search-nickname`, `search-typing-cost`, `header-members-toggle` | PASS | |
| `content-copy-image`, `content-embed`, `content-invite`, `content-download`, `transfers-panel-ui`, `taskbar-progress`, `settings-network-caps` | PASS | |
| `composer-attach`, `composer-drop`, `composer-paste-image`, `composer-upload-refused`, `composer-attach-media`, `content-rows`, `content-scroll-fixture` | PASS | `content-rows` asserts only that rows exist (B-8) |
| `emoji-picker`, `emoji-frequent`, `input-atoms`, `gif-picker`, `chat-code-block`, `composer-code-panel`, `composer-type-to-focus`, `composer-idle`, `composer-typing-cost` | PASS | `composer-typing-cost`: 43 keys, 1.00 frame per key, list frames 0 |
| `regional`, `settings-appearance-apply`, `dm-send-receive` | PASS | |
| `media-video-play`, `media-audio-play`, `media-persist`, `media-keys`, `media-resume-volume`, `media-poster`, `media-output-device`, `media-rotation`, `media-memory` | PASS | null sinks only |

Unit tests were not run (no builds); where a row leans on them they are cited from the code.

## Rows

### 5.1 Channel types

Holds. Create (text, voice, category, encrypted), rename (in channel settings), delete (menu, plain confirm) and
drag reorder within and across categories are the renderer's (`decibell-servers/src/create_channel.rs`, `reorder.rs`)
and each has a stack self-test that passed today (`channel-create-delete`, `channel-reorder`, `channel-settings-echo`).

### 5.2 Channel settings

Implemented rule for rule, with a state the user can get stuck in, a rule only unit-tested and a polish
difference. One window and one draft
(`decibell-server-settings/src/channel/mod.rs:75-133`, the renderer's `draft.ts` field for field), the save settles
on the echo, closing with changes shakes the bar (`mod.rs:371-379`), Retention only for text channels, delete and
wipe on a plain `ConfirmModal` (`mod.rs:671`), the last text channel not deletable (`mod.rs:526`), the topic box
disabled without Manage Channels (`overview.rs:38`). Self-tests `channel-settings-echo`, `channel-settings-more`,
`category-sync` passed, and `server-settings-narrow` (the 64 px rail below 1024 px) on its second run (the first fell
in the locked-desktop window, see the test table).

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-1 | untested | S4 | "Permissions list only the bits that apply to the channel type (categories keep all)" is checked by a unit test of the bit list only; no self-test looks at which bits the Permissions tab lists for a voice channel or a category (`category-sync` opens a category's tab for its sync switch only; the overwrite edits are on text channels' Send Messages). | unit `decibell-model/src/stores/permissions.rs:409`; `decibell-server-settings/src/selftests_admin.rs:809` (`check_channel_more`) and `selftests.rs:1084` (`check_channel`) | S **Fixed: gpui-client: self-tests for the lone media link, the faded pending bubble, a retention sweep and the Permissions tab's bits (audit 2, B-14, B-12, B-5, B-1)** (`channel-permission-bits`: #general lists general + text, Lounge general + voice, the Staff category its channels follow all fourteen) |
| B-2 | bug | S3 | A channel deleted (or hidden from us) while its settings are open leaves an invisible modal: the window renders an empty `div` once the channel is gone, so nothing is drawn and nothing takes Escape, while `overlays.active_modal` stays "channel-settings"; the composer's type-to-focus stays off ("a modal owns the keyboard") until some other modal is opened and closed. The renderer returns `null` the same way but registered its Escape listener before that return, so Escape still closes it there. | `decibell-server-settings/src/channel/mod.rs:519` (`let Some(channel) = self.channel(cx) else { return div() };`); `host.rs:150-189` (closes only when the overlay store says so); `decibell-composer/src/composer.rs:450-454`; `electron-client/src/features/servers/ChannelSettingsModal.tsx:186-196` | S **Fixed: gpui-client: a modal whose channel or community goes closes by itself (audit 2, B-2)** (+ `852ef408`; checked as well: Server Settings has no permission gate, its tabs already fall back to Overview, it closes now when its community leaves the screen (kicked, banned, a switch); the invite dialogs close when no community is on screen; a role delete confirmation whose role went and the sidebar's channel delete confirmation whose channel went are dropped; the Members tab's moderation dialog and the user menu's dialogs hold a snapshot, stay visible and take Escape, the server refuses what they ask; the profile modal, the sync prompt and the create-channel dialog draw from their own state. Self-test `channel-settings-gone`, 4 passes) |
| B-3 | differs | S4 | The topic's bytes-left counter has proportional digits; the renderer's has `tabular-nums`, so the number shifts width as it counts. The kit's `Label` has no tabular option (only `decibell_text::Engine::tabular`). | `decibell-server-settings/src/channel/overview.rs:66-72`; `electron-client/src/features/servers/channelSettings/OverviewTab.tsx:77` | S **Fixed: gpui-client: tabular figures for the counters that change as you type or drag (audit 2, B-3)** (`Label::tabular`: the topic counter, the bitrate value, the slowmode countdown; IBM Plex Sans is tabular already, Mona Sans isn't) |

### 5.3 Topics

Holds. One line (the input buffer turns line breaks into one space and drops control characters whenever a byte
cap is set, as `clampLine`: `decibell-text/src/input/buffer.rs:351-369`), 1,024 bytes cut on a character boundary
(`input-bytes-cap`), the encrypted channel's note "Topics aren't encrypted. The server host can read them."
(`overview.rs:54-61`, asserted by `channel-settings-more`), the header topic drawn live (`channel-settings-more`).

### 5.4 Encrypted text channels

`channel-create-delete`, `composer-vault-newcomer`, `search-encrypted` passed; `composer-vault` failed once (B-4) and
passed on its rerun. Code read: chosen at creation, off by default (`create_channel.rs:60,70,105`), fixed (Overview
shows a pill, `overview.rs:111-117`); every send and edit carries the channel's flag (`decibell-model/src/actions/chat.rs:491,567,819`)
and an edit re-seals the attachments' keys (`chat.rs:783-804`). A channel list that has not arrived reads as "not
encrypted" (`decibell-model/src/events/chat.rs:49-54`), which the community refuses for an encrypted channel, so
the bubble is withdrawn with the text back: no plaintext leaves into a sealed channel.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-4 | question | S3 | After an epoch rotation, a member who holds keys and is online can't read new messages until a filler's walk reaches them: the minting client seals the new epoch only to itself, the identities it has cached and 16 lookups, and everyone else waits for the filler the community names, paced to central's identity lookups (all of Daily Gaming's ~300 members at about 4 a second), or for the next holder to come online if the minting client went away. Today `composer-vault` failed on exactly that: #vault's epoch 24 was minted at 16:16:03 by a perf3 client (another run; the cause of the rotation unknown), this run of the test (16:23:31 to 16:25:02) sealed its message with it, and perf4 (online in `decibell-headless`) got its epoch-24 blob only at 16:24:11, eight minutes after the epoch was minted and after the message had reached it; the test's 60 s wait for perf4 to open the message ran out. Shared core design (review B12), not new; is a minute or more of unreadable messages after every member leaves an encrypted channel acceptable, or should online members be sealed to first? | `crates/decibell-core/src/e2ee/channel_keys.rs:20-23, 52-58, 590-615` (repository root path); `#vault` rows of `channel_key_epochs` / `channel_key_blobs` in the stack's `communities/gaming/community.db` (epoch 24: created 1796310963, perf4's blob 1796311451); `composer-vault` log (test table) | M **Fixed: core: an encrypted channel's key goes first to who is reading it (audit 2, B-4)** + **core: a fill walk under way yields to the next one** (cause: other self-tests' `ht…` throwaways join and leave Daily Gaming, each removal makes #vault's rotation due; perf3 rotated at sign-in on a fresh profile, sealed to itself and sixteen seeded members without keys (join order); the filler's publish waited for 32 sealed or the page's end, ~50 s, and the session ended first. No wire change: recent posters / reply targets and viewers known to have keys first, a publish as soon as they are sealed and every 2 s, a running walk yields to a new request. `composer-vault` 20 passes in a row, `composer-vault-newcomer` 76 s → 7 s. "Online now" beyond who posted needs the roster's online flags in the core: they pass through `src/net`, another agent's) | **The review's caveat (a just-removed recent poster sealed ahead) fixed: core B-4: seal a rotated key ahead only to members the community lists as viewers now**

### 5.5 Retention

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-5 | untested | S3 | What the client does when the sweep runs is unit-tested only: pruned messages leaving an open list (`CHANNEL_PRUNED`) and a live attachment turning into its tombstone. No self-test drives a sweep on the stack; the tombstone is checked only as a fixture row whose height `content-rows` dumps without asserting. | unit `decibell-model/src/chat/slice/tests.rs:129` (a randomised sequence that includes `apply_pruned`, `slice.rs:799`); `decibell-chat-content/src/selftests.rs:483` (`ensure!(!rows.is_empty())` only) | M **Fixed: gpui-client: the retention sweep's tombstones reach a loaded list (audit 2, B-5)** (`content-retention` ×3, fixture: CHANNEL_PRUNED as the sweep broadcasts it, rows above the one read leave 0 px, the tombstone drawn; it found that the model, like the renderer, ignored the tombstones. A sweep on the stack isn't possible: a day's retention at least, every 10 min, and the stack is never seeded with old rows) |
| B-6 | question | S4 | `docs/FEATURES.md` says a purged attachment leaves a "cleaned up after N days" tombstone; both clients write "FILENAME (deleted by retention policy)". The catalogue or the code? | `decibell-chat-content/src/attachments.rs:527`; `electron-client/src/features/chat/AttachmentList.tsx:935` | S **Fixed: docs/FEATURES.md says what both clients write ("FILENAME (deleted by retention policy)")** |

### 5.6 Roles

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-7 | untested | S3 | "Members with this role can manage each other" (nicknames + voice moderation only) has a switch but no self-test: every test creates its roles with `manage_each_other: false` and none toggles it or checks what it allows. `roles-edit-echo` edits colour and a bit through the tab's model (`t.change`), not by clicks (`roles-reorder` clicks the colour picker). | `decibell-server-settings/src/server/roles.rs:1334-1345`; `selftests_admin.rs:364`, `selftests.rs:1099`, `selftests.rs:886-899` | M **Fixed: gpui-client: self-tests for manage-each-other and the list's geometry across themes, sizes and scales (audit 2, B-7, B-8, B-9)** (`roles-manage-each-other` ×3: the switch clicked on; dave sets erin's nickname from the Members tab and server-mutes / unmutes her; kick, timeout and removing the shared role refused by the community. Seen: dave's row still offers the roles editor on a peer (`Acts::roles` doesn't look at the target, as Electron's `MembersTab.tsx:127`); only roles below his own are removable there, and adding a lower role to a peer was not tried) |

### 5.7 Permission bits

Holds. The 24 bits of `proto/messages.proto:1867-1894` are `decibell-model/src/stores/permissions.rs:13-40` value
for value (compared one by one); the tabs and menus they gate were exercised by `server-settings-open`,
`channel-settings-echo` (SEND_MESSAGES denied by an overwrite) and `user-menu-moderation`, all passed.

### 5.8 Channel overwrites

Holds. Role and member overwrites staged, saved and echoed (`channel-settings-echo`, `channel-settings-more`), a role
deny enforced on a second session (`channel-settings-echo`), kept on a Keep drop (`category-sync-drop`).

### 5.9 Category sync

Holds. Opt-in following, Sync all, and the Sync / Keep / Cancel prompt on a drop into a syncing category
(`decibell-servers/src/reorder.rs:144-160, 605-613`) passed `category-sync` and `category-sync-drop`.

### 6.1 Message list

The list's arithmetic holds where I could read it end to end: rows keep content coordinates and are re-laid out
outward from the first on-screen row, so a page spliced above changes neither the anchor's top nor the position
(`decibell-chat/src/list/core.rs:232-248, 299-404`); rows are drawn at `round(top × scale) − round(position × scale)`
(`list/element.rs:194-197`) and the bottom snap follows the last row's drawn bottom (`core.rs:465-475`, the
2026-12-02 fix); every quad is snapped by GPUI itself (`vendor/gpui-src/crates/gpui/src/window.rs:3814-3824`), so
a fractional row height leaves no soft edge. Day dividers, grouped runs, faded pending bubbles, jumps, the pill and
the position kept per channel are built (`list/view.rs`, `row.rs:1387-1591`); cached slices of a community that
reconnected are marked stale (`decibell-model/src/chat/cache.rs:140-173`). What is unproven is the geometry against
any reference; and three defects, two of them resource ones. Passed: `chat-history` (a page above, a live message and
a page mid-wheel move the read row 0 px; a new message stays flush), `chat-live` (2,000 messages paged back, 0 px on
every page, a jump, the present), `chat-pane-live`, `chat-switch`, `chat-resize`, `chat-selection`,
`chat-scroll-spec`, `chat-rows`, `chat-idle`, `chat-hover`, `composer-type-send` (the pending bubble, then settled);
`chat-live` and `chat-pane-live` on their second run (the first fell in the locked-desktop window).

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-8 | untested | S3 | No self-test checks a row's height or top against anything: `chat-rows` and `content-rows` pass whenever the list has a row and only write a dump; the comparison with the renderer is an offline script that needs Electron's captures (and Electron has no Pure Black, the default theme). A height regression in any row type (code, math, replies, embeds, tombstones, cards) fails nothing. PARITY's "at Electron's heights" for 6.1, 6.2, 6.3, 6.5, 6.6 and 6.11 rests on that script's runs of 2026-11-27/29, before the owner's theme and font changes. | `decibell-chat/src/selftests.rs:753-777` (`ensure!(!rows.is_empty())`), `decibell-chat-content/src/selftests.rs:466-489`; `tools/electron-captures/chat-rows.mjs:1-15` | M **Fixed: gpui-client: self-tests for manage-each-other and the list's geometry across themes, sizes and scales (audit 2, B-7, B-8, B-9)** (`chat-geometry`: every row of both chat fixtures, four themes, scales 1 and 2, zero tolerance against `crates/decibell-chat/tests/data/row-geometry.json`, generated from this build. Justified from the tokens: the one-line grouped row, 2 px + the line box floor₁/₆₄(14.5 × leading-body) = 22.578125 px (Pure Black pair, 1.42) / 23.015625 px (Nocturne, Matinee, 1.45) at both scales; every other row (headers, replies, code, math, attachments, multi-line) is as built. The content fixtures' rows are not stored yet) |
| B-9 | untested | S3 | The 0 px rule and the flush bottom (the class of the 2026-12-02 `ListCore::snap` flaw) are self-tested in one theme (the default), at text size 1 and the desktop's scale only: `chat-history` and `chat-live` never switch theme, text size or scale. Other themes, text sizes and fractional scales are covered only by a unit test of `ListCore` with synthetic heights. | `decibell-chat/src/selftests.rs:209-309` (no theme / text-size change); unit `list/core.rs:570-596` (scales 1, 1.25, 1.5, 2, synthetic 1/64 px heights) | S **Fixed: gpui-client: self-tests for manage-each-other and the list's geometry across themes, sizes and scales (audit 2, B-7, B-8, B-9)** (`chat-geometry`: X11 children at `GPUI_X11_SCALE_FACTOR` 1, 1.25, 1.5, 2; four themes × the 13 text sizes; a live message moves the read row 0 px, a new last row ends within half a device pixel of the viewport's bottom: exactly half at 1.25 in the Pure Black pair at 15.5 px, the bound rows of 1/64 px allow) |
| B-10 | bug | S3 | The shared image cache that draws the rows' avatars (and the server bar's tiles, member and voice avatars) evicts by last use, so with more than 24 MiB or 400 images drawn per frame it evicts pictures that are on screen: the next frame re-creates the entry, `use_image` returns nothing (the letter shows), the decode's completion notifies the view, that frame's load evicts the next-oldest drawn picture, and so on: a decode loop and flicker that never rests. One server tile decodes at 880 × 302 (1.06 MB) and an avatar at 256 × 256 (256 KiB), so about 15 communities with pictures plus 35 avatars on screen reach it. Not reproduced (the stack's three communities stay under the budget). | `decibell-common/src/image_cache.rs:114-163, 196-219` (evicts the oldest `used`, whatever was drawn this frame); `vendor/gpui-src/crates/gpui/src/elements/image_cache.rs:219-221` (`use_by(current_view)`); `list/element.rs:302-308`; `decibell-picture-editor/src/lib.rs:105-110` | M | **Fixed: gpui-client image cache: what a drawn element uses is never freed (audit 2: D-25, A-6, B-10, A-7)**
| B-11 | bug | S4 | In the two Pure Black themes (the default) every icon the list paints (hover actions, reply glyphs, locks, code-block buttons, download buttons) allocates a new `String` per paint for its `#stroke-scale=` path, and every kit `Icon` does the same per render: a per-frame allocation on the scroll path. | `decibell-chat/src/row.rs:1311-1316`; `decibell-ui/src/icon.rs:71-77`; `decibell-theme/src/native.rs:493, 509` | S **Fixed: gpui-client: an icon's stroke path is built once per icon and scale (audit 2, B-11)** (decibell-ui `tests/icon_paths.rs`: 600 frames of a screen of icons, 0 allocations after the first) |
| B-12 | untested | S4 | Faded pending bubbles: tests check the model's `pending` flag, never that the row is drawn faded (name, time, text, media at half alpha). | `decibell-composer/src/selftests.rs:679-680`; `decibell-chat/src/row.rs:1391` | S **Fixed: gpui-client: self-tests for the lone media link, the faded pending bubble, a retention sweep and the Permissions tab's bits (audit 2, B-14, B-12, B-5, B-1)** + **gpui-client: content-pending-faded reads the colours a row hands the painter; clippy (audit 2, B-12, B-2)** (`content-pending-faded` ×3: name, time and text painted at alpha 0.5 pending, 1.0 settled in place. Read from the row's paint (a probe), not from pixels: the patched GPUI reads a frame back only for scenes with video surfaces) |
| B-13 | bug | S4 | The list's "today" moves on at midnight by a timer of the monotonic clock, which stops while the machine sleeps: a laptop suspended across midnight wakes with yesterday as "today" (yesterday's messages with a bare time, no "Yesterday") until the timer's remaining awake time runs out, up to 24 h; switching channel fixes the open list (a new list reads the date). The renderer has no midnight refresh at all, so this is no worse than Electron, only not what the code's comment promises. | `decibell-chat/src/list/view.rs:430-444` (`timer(Duration::from_secs(wait))`); `vendor/gpui-src/crates/gpui_linux/src/linux/dispatcher.rs:76` (`calloop::timer::Timer::from_duration`, which is `Instant::now() + duration` in calloop 0.14.5's `src/sources/timer.rs:63-65`; the locked 0.14.3 wasn't in the local registry to read) | S **Fixed: gpui-client: the list's "today" follows a wake from sleep and a window activation (audit 2, B-13)** (unit test; a real suspend across midnight is on the owner's list) |

### 6.2 Formatting

Parsing, highlighting and TeX equal the renderer's by unit differentials (cited in PARITY; not rerun: no builds);
the composer's preview strip, code panel and a code block's copy / expand passed (`composer-type-send`,
`composer-code-panel`, `chat-code-block`, `composer-typing-cost`). How the formatted rows are drawn (bold, italic,
underline, strike, inline code, math, autolinks) is asserted by no self-test: B-8.

### 6.3 Emoji

Holds. The picker, Frequently used, atoms in the composer and the info popover on a message's emoji passed
(`emoji-picker`, `emoji-frequent`, `input-atoms`, `chat-message-ui`). Twemoji drawing in rows is asserted only
through `chat-message-ui`'s popover on a message's emoji (its box exists); the jumbo rows' sizes fall under B-8.

### 6.4 GIFs

`gif-picker` passed against the canned provider (debounced search, paging, the unfiltered switch, a pick sends the
URL); the real KLIPY / GIPHY search needs the owner's key (PARITY's steps stand).

### 6.5 Link previews

`content-embed` (a loopback page's card, the Privacy toggle, a sender without Embed Links) and `content-invite` passed.

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-14 | untested | S3 | "A message that is only a media link hides the URL" has no self-test assertion: `content-rows` lays the fixture's lone GIF link out but asserts nothing about it, and `content-embed` / `content-invite` post page and invite links (cards), not a lone media link. | `decibell-chat-content/src/embeds.rs:61` (`lone_link`); `decibell-chat-content/src/selftests.rs:483` | S **Fixed: gpui-client: self-tests for the lone media link, the faded pending bubble, a retention sweep and the Permissions tab's bits (audit 2, B-14, B-12, B-5, B-1)** (`content-lone-link`) |

### 6.6 Attachments

The owner's picture-cache changes (`e2fd1b3a`) hold where it matters most: a picture some list wants (every row
within 800 px of the viewport) is pinned and never evicted, so a budget can't take a picture off the screen
(`decibell-chat-content/src/pictures/mod.rs:714-742`); unwanted waiting keys are dropped and their fetches cancelled
(`mod.rs:493-518`); an off-screen GIF falls back to its first frame and releases the rest (`mod.rs:917-968`); the
decoded-bytes total stays consistent across those paths (read end to end). `composer-attach`, `composer-drop`,
`composer-paste-image` (X11), `composer-upload-refused`, `composer-attach-media`, `content-images-live`,
`content-scroll-images`, `content-scroll-fixture`, `content-cache-bound`, `content-gif`, `content-download` and
`content-rows` passed. Defects:

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-15 | bug | S3 | "Two decodes at a time" doesn't hold while scrolling: a cancelled key's decode task is dropped and its slot freed at once, but the decode is one synchronous call inside `background_spawn`, so it runs to the end (full-size RGBA included) while `pump` starts two more. Under a fast scroll the running decodes are bounded only by GPUI's four Linux dispatcher threads (patch 0053), which other background work shares. | `pictures/mod.rs:500-505` (`self.decoding.remove(key)`), `558` (`while self.decoding.len() < DECODES`), `576-588` (`decode_any` runs in one poll); `vendor/gpui-src/crates/scheduler/src/executor.rs:436-441` (drop cancels, a running poll is not interrupted) | M **Fixed: gpui-client: a picture decode holds its slot until it really ends (audit 2, B-15)** (unit tests: 200 rows scrolled with slow decodes, peak 2, more without the fix; `content-scroll-fixture` and `content-scroll-images` count at most 2 executing) |
| B-16 | bug | S3 | Pictures from the network are decoded with the image crate's default limits only: up to 512 MiB per decode (no dimension cap), the whole file decoded before the crop and shrink. A small, highly compressible PNG behind a link preview (or a picture attachment's original in the viewer) can make the client allocate hundreds of MB, two or more at once (B-15). Animations do have a 16 MP cap. | `decibell-attachments/src/thumbs.rs:103-110`; `pictures/decode.rs:176-199`; `~/.cargo/registry/src/*/image-0.25.10/src/io/limits.rs:54` (`max_alloc: Some(512 * 1024 * 1024)`); `pictures/anim.rs:53-60` | S **Fixed: gpui-client: network pictures are measured from their header and refused over the caps (audit 2, B-16)** (caps 32,768 px a side, 2²⁶ px, 256 MiB, 64 MiB of frames for GPUI; bombs in JPEG, PNG, GIF, WebP, BMP refused with no allocation over 131 KiB. Not changed: `decibell-shell/src/server_bar.rs:116`, another agent's file, keeps its own data-URL decode and should call `decibell_model::network_picture::image`) **Fixed: gpui-client server bar: a community's picture goes through the network picture bound** (the hygiene pass; every other decode of network bytes checked) |
| B-17 | untested | S3 | `content-cache-bound` can't see the owner's new idle tier (4 MiB once no list wants pictures). It keeps the list entity alive across "Home" (`let (_, list) = open_channel(…)` lives to the end of the function), so the list's `leave` never runs and its rows stay wanted; and it asserts unwanted pictures ≤ 12 MiB (the active tier) and the encoded cache ≤ 16 MiB (budget 8 MiB). Today's run shows exactly that: after Home, 29 pictures, 7,896 KB decoded, 7,089 KB of them unwanted (above 4 MiB), 807 KB still wanted, private memory 138.4 MB before and after leaving; PASS. Whether the product drops to 4 MiB when the list really goes is therefore unknown (not traced further). | `decibell-chat-content/src/selftests.rs:736-785` (`list` held; 782-784 the bounds); `pictures/mod.rs:48-56, 356-362`; log `content-cache-bound` 2026-12-03 (test table) | S **Fixed: gpui-client: self-tests for the lone media link, the faded pending bubble, a retention sweep and the Permissions tab's bits (audit 2, B-14, B-12, B-5, B-1)** (that commit carries the change to `content-cache-bound` too: it drops its list, checks it is gone and asserts the declared budgets; the product holds them: 3,558 KB decoded after Home ≤ 4 MiB, encoded 8,187 KB ≤ 8 MiB) |
| B-18 | question | S4 | A GIF or WebP over 4 MiB is never kept encoded, and leaving the screen releases its frames, so every scroll back fetches the whole file again (from the community, or from the remote host for a GIF link) before it can move. Intended trade of `e2fd1b3a`, or should a recently shown animation's file be kept? | `pictures/mod.rs:48-50, 1365-1372, 970-1031` | S | **Fixed (owner decision a15):** 32 MiB in-memory `large_anims` LRU for >4 MiB animations (sharing `Bytes`, oldest evicted first), `Pictures::clear` wired on sign-out, unit tests and extended `content-gif` / `content-cache-bound`.

Per-server size cap and the free-space refusal are the server's (both clients rely on the 413 / 507, as
`composer-upload-refused` shows); inline caps 550 × 350 / 440 × 280 are in `decibell-chat-content/src/sizing.rs`.
The Wayland paste paths still need the owner (PARITY's steps stand).

### 6.7 Media playback

`media-live`, `media-sealed`, `media-video-play`, `media-audio-play`, `media-persist`, `media-keys`,
`media-resume-volume`, `media-poster`, `media-output-device` (null sinks), `media-rotation`, `media-memory` passed, and
`media-idle` on its second run (the first fell in the locked-desktop window).

| id | kind | sev | what is wrong | evidence | fix |
|---|---|---|---|---|---|
| B-19 | question | S4 | `docs/FEATURES.md` says the players "survive scrolling and channel switches"; both clients stop a playing attachment when its channel is left (the renderer's `clearChannel`, `media-persist` asserts the stop). The catalogue's wording is wrong, not the code. | `electron-client/src/features/chat/videoPlaybackState.ts:90-104, 134-140`; `media-persist`'s description in `--selftest list` | S **Fixed: docs/FEATURES.md says leaving the channel stops a playing attachment, in both clients** |

Sound by ear and the 4:4:4 picture beside Electron still need the owner (PARITY's steps stand).

### 6.8 Image viewer

Holds. `content-viewer`, `content-viewer-tools` and `content-copy-image` passed (the first two on their second run:
their first runs fell in the locked-desktop window). The owner's changes here (`e2fd1b3a`, `d20ecf33`) release the detail, turned and wash pictures from the atlas when a session ends or a
picture is replaced, and drop the chrome palette (`decibell-chat-content/src/viewer/mod.rs:847-893, 949-968,
1689-1730, 1809-1820`): read, correct. A session keeps the original's full decode (`session.full`) for its life,
bounded only as B-16 says.

### 6.9 Transfers panel

`transfers-panel-ui`, `content-download`, `taskbar-progress`, `settings-network-caps` and `composer-vault` (a sealed
file through the manager, on its rerun) passed. Show in folder and Open hand paths to the desktop: the tests record the path
only, so the desktop side still needs the owner (PARITY's steps stand).

### 6.10 Edit / delete

Holds. `composer-edit`, `chat-delete-others`, `chat-delete-refused`, `chat-message-ui` and `composer-vault` (an edit
stays sealed, on its rerun) passed. An edit is not optimistic and a failed edit call is only logged
(`decibell-model/src/actions/chat.rs:808-834`), as the renderer's (`ChatPanel.tsx:803`); a delete goes at once and
comes back on a refusal or after 5 s (`chat.rs:852-878`).

### 6.11 Replies

`composer-reply`, `chat-replies` and `chat-message-ui` passed. The spine's look beside Electron's is the
owner's eye (and its height falls under B-8).

### 6.12 Send pacing

Holds. `composer-burst`, `composer-refused`, `composer-echo-watchdog` and `composer-echo-reconnect` passed. The
pacer spends a token when the call returns and runs one call per community at a time
(`decibell-model/src/chat/pacing.rs:83-145`); under a dropped connection a send whose call fails is withdrawn with
its text back (`actions/chat.rs:596-612`, the renderer's `ChatPanel.tsx:637-647`, which also overwrites what was
typed since), and the echo watchdog never withdraws while the community is down (`actions/chat.rs:683-740`).

### 6.13 Slowmode

Holds. `composer-slowmode` passed. Bypass for the owner and Manage Messages in the channel
(`decibell-model/src/chat/slowmode.rs:45-51`, the renderer's `slowmode.ts:30-36`); the countdown wakes on whole
seconds only while a window runs (`decibell-composer/src/composer.rs:664-692`).

### 6.14 Drafts

Holds. `composer-draft`, `dm-send-receive` and `composer-refused` passed; drafts are kept per channel and per
conversation in memory (`decibell-model/src/chat/drafts.rs`); the echo watchdog's restore never overwrites what was
typed since (`drafts.rs:74-91`), while a send that fails to leave does, as the renderer's (6.12).

### 6.15 Message search

Holds. All fourteen `search-*` self-tests and `header-members-toggle` passed. Code read: one search at a time, an
answer to a superseded search dropped, "too fast" answers retried after `retry_after_ms` (≤ 5 s, a bounded number of times),
8 s without an answer ends in the error state with Try again (`decibell-model/src/chat/search.rs:557-680`); a request
that can't leave (the community down) ends in "Couldn't reach the server." (`search.rs:613-627`). Highlight marks map
folded matches back to character boundaries of the original text, so no slice can split a character
(`decibell-search/src/highlight.rs:91-124`).

### 6.16 Time format

Holds. `regional`, `settings-appearance-apply` and `chat-message-ui` passed. The 12 / 24-hour setting re-labels an
open list at once (`decibell-chat/src/list/view.rs:295-302`). The day labels' midnight refresh is B-13 under 6.1.
