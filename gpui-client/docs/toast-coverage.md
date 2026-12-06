# What a toast covers (owner decision a1, measured again 2026-12-06)

**Where toasts sit now** (a1, 2026-12-05): centred over the middle view (the chat column, a DM conversation,
Home, the voice pane, Discover), 14 px under its 48 px header (14 px under its top where it has no header:
Discover, an empty DM), and above every layer (`TOAST_PRIORITY`), Settings and dialogs included: the owner's
answer is that a toast may cover a dialog's or a settings tab's first row for its 5 seconds ("We can change it
later if needed"). Without the shell (the sign-in page, a screen with no main view) they sit 46 px under the
visible top, centred on the window. A stack wider than the window is clamped 8 px inside it. "New sign-in to your
account" is no longer a toast but a banner above the server bar, so no toast lasts 20 s now; every toast here goes
after 5 s unless its sender sets another time. This page measures what toasts lie over where they sit now.

**Method** (`crates/decibell-app/tests/toast_coverage.rs`, `--features capture`, 2026-12-06, Pure Black, scale 1):
the four main views (`main-server`, `main-home`, `dm-plain`, `voice-stage-4`) and every dialog and settings tab
with a screen in the registry, opened as `decibell-capture` opens it (the fixture, the app's root with its toast
stack), at the 1280 × 800 default and the 800 × 600 minimum; one toast at a time, its entrance finished: a
one-line, title-only toast ("Encryption unlocked", success) and a two-line one ("Signed out" / "2 other devices
were signed out.", success, what Settings → Devices raises after "Sign out of all other devices"). The toast's
drawn bounds come from its probe; the controls' from the census of the kit's controls (buttons, icon buttons,
links, switches, checkboxes, segments, selects, fields, sliders, settings tabs: `decibell_harness::probes::control`)
plus every element a feature probes for its self-tests (links, rows, tabs, tiles: shown as `[probe]`). Under a
dialog card, a settings window or the Go Live card ("Inside") only what that container lays out counts: what is
laid out before it (the page behind it, which it covers anyway) is left out, by the order in which the frame lays
things out (the census's clock); for a dialog or settings window, only what lies inside its rectangle. "Window"
means a main view or a screen without such a container: every control there counts. "(part)" = the toast covers
part of it; no mark = all of it. Each screen starts with no toast area recorded (the measurement opens a new app
per screen on one thread, and a new app's first window has the same id; before 2026-12-06 a screen without the
shell was measured at the previous screen's middle view).

**Sizes** (drawn; numbers from the window's top-left, 1 px above the visible top): a title-only toast is 41 px tall
and as wide as its title (194 px for "Encryption unlocked"); the two-line one is 65 px tall and 271 px wide (cards
grow up to 440 px). Top: 160 px in every view with the shell at both sizes (the middle views' content starts at the
same height whichever view it is); 47 px without the shell (`kit-dialogs`, the picture editor's two screens).
Across: centred on the middle view, so over Settings, dialogs and Go Live opened from Home (or a voice pane, or a
DM) the toast is centred at x ≈ 760 at 1280 × 800 and 520 at 800 × 600, and opened from a text channel with its
member list at x ≈ 630 and 390; without the shell on the window's centre (640 and 400). `kit-toast-input` reads 46 px
and `shell-toast-place` 14 px under each middle view's header in the real window.

**Summary: 57 of 172 placements lie over at least one control.**
- **Main views:** the voice stage's first row of tiles (the top of two participant tiles) at both sizes; Home's
  "Add friend" (part) at 800 × 600 under the two-line toast; nothing in a text channel or a DM.
- **User Settings** (centred on Home's middle): Account's card, and at 800 × 600 its "Add a picture" button and,
  under the two-line toast, part of "Change username" and "Change password"; Appearance's first two theme cards;
  Audio's input-device select (both sizes, both toasts); at 800 × 600 Privacy's "Reset keys" while the keys are
  locked (part under one line, all of it under two), and Network's "Change…" (part, two lines). Devices, Privacy
  (unlocked), Keybinds, Codecs and About: nothing.
- **Server Settings** (centred on the chat column): Members' search and role filter (1280 × 800); Roles' list
  and its Display / Permissions section tabs (both sizes; at 800 × 600 under two lines also the permission search
  or the holders search); the colour picker's field (800 × 600); Audit Log's search (1280 × 800). Overview, Bans,
  Storage, transfer ownership: nothing.
- **Channel Settings:** Overview's name field (1280 × 800); Permissions' "add" target (part, or all of it under
  two lines at 800 × 600). Retention: nothing.
- **Go Live:** its options panel (1280 × 800), part of its ✕ under the two-line toast at 1280 × 800, and part of
  the Sharp and Smooth presets under the two-line toast at 800 × 600.
- **Dialogs:** part of the profile's "Remove friend" at 800 × 600. No control of the kit's own dialogs
  (passphrase, rename, password, nickname, ban, the confirmations, custom status), of the picture editor or of the
  join dialog is under a toast at either size.

A toast blocks the clicks it covers (`occlude`) until it is closed or times out (5 s).

**Against the measurement before the move** (2026-12-04, toasts centred on the window 158 px down, 53 of 156
placements over a control): on the same 39 screens, 52 of 156 placements lie over a control now. The move kept
toasts at about the same height (1 px lower), so over Settings and dialogs they still lie across the first row;
what changed is the column they centre on. Over Server and Channel Settings, opened from a text channel, the
toast moved 10 px left and covers what it covered. Over user Settings, opened from Home, it moved 120 px right and
now also lies over Account's picture button (800 × 600), Privacy's "Reset keys" while the keys are locked
(800 × 600), Network's "Change…" (800 × 600, two lines) and, already under one line, Audio's input select at
1280 × 800, while which of Appearance's first two theme cards it touches changes with the size. Part of the difference is the method, not the move: the
earlier table counted controls laid out under a modal (the rename and password dialogs' Account links behind
them, the member list behind the join dialog and the profile, a participant tile behind Go Live), which this one
leaves out; and its two-line toast was the 20 s "New sign-in", which is a banner now.

| Screen | Window | Toast (top–bottom, left–right, px from the window's top-left) | Inside | Controls it lies over |
|---|---|---|---|---|
| `main-server` | 1280×800 | one line: 160–201, 533–727 | window | nothing |
| `main-server` | 1280×800 | two lines: 160–225, 495–766 | window | nothing |
| `main-server` | 800×600 | one line: 160–201, 293–487 | window | nothing |
| `main-server` | 800×600 | two lines: 160–225, 255–526 | window | nothing |
| `main-home` | 1280×800 | one line: 160–201, 663–857 | window | nothing |
| `main-home` | 1280×800 | two lines: 160–225, 625–896 | window | nothing |
| `main-home` | 800×600 | one line: 160–201, 423–617 | window | nothing |
| `main-home` | 800×600 | two lines: 160–225, 385–656 | window | [friends-add] (part) |
| `dm-plain` | 1280×800 | one line: 160–201, 663–857 | window | nothing |
| `dm-plain` | 1280×800 | two lines: 160–225, 625–896 | window | nothing |
| `dm-plain` | 800×600 | one line: 160–201, 423–617 | window | nothing |
| `dm-plain` | 800×600 | two lines: 160–225, 385–656 | window | nothing |
| `voice-stage-4` | 1280×800 | one line: 160–201, 663–857 | window | [participant-tile:1] (part), [participant-tile:2] (part), [voice-stage] (part) |
| `voice-stage-4` | 1280×800 | two lines: 160–225, 625–896 | window | [participant-tile:1] (part), [participant-tile:2] (part), [voice-stage] (part) |
| `voice-stage-4` | 800×600 | one line: 160–201, 423–617 | window | [participant-tile:1] (part), [participant-tile:2] (part), [voice-stage] (part) |
| `voice-stage-4` | 800×600 | two lines: 160–225, 385–656 | window | [participant-tile:1] (part), [participant-tile:2] (part), [voice-stage] (part) |
| `settings-account` | 1280×800 | one line: 160–201, 663–857 | settings window | [account-card] (part) |
| `settings-account` | 1280×800 | two lines: 160–225, 625–896 | settings window | [account-card] (part) |
| `settings-account` | 800×600 | one line: 160–201, 423–617 | settings window | [account-card] (part), [account-change-picture] (part), button “Add a picture” (part) |
| `settings-account` | 800×600 | two lines: 160–225, 385–656 | settings window | [account-card] (part), [account-change-picture] (part), [account-password] (part), [account-rename] (part), button “Add a picture” (part) |
| `settings-devices` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-devices` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-devices` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-devices` | 800×600 | two lines: 160–225, 385–656 | settings window | nothing |
| `settings-appearance` | 1280×800 | one line: 160–201, 663–857 | settings window | [theme-card:pure-black-oled] (part), [theme-card:pure-black] (part) |
| `settings-appearance` | 1280×800 | two lines: 160–225, 625–896 | settings window | [theme-card:pure-black-oled] (part), [theme-card:pure-black] (part) |
| `settings-appearance` | 800×600 | one line: 160–201, 423–617 | settings window | [theme-card:pure-black-oled] (part) |
| `settings-appearance` | 800×600 | two lines: 160–225, 385–656 | settings window | [theme-card:pure-black-oled] (part), [theme-card:pure-black] (part) |
| `settings-privacy` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-privacy` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-privacy` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-privacy` | 800×600 | two lines: 160–225, 385–656 | settings window | nothing |
| `settings-privacy-locked` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-privacy-locked` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-privacy-locked` | 800×600 | one line: 160–201, 423–617 | settings window | [e2ee-reset] (part), button “Reset keys” (part) |
| `settings-privacy-locked` | 800×600 | two lines: 160–225, 385–656 | settings window | [e2ee-reset], button “Reset keys” |
| `settings-audio` | 1280×800 | one line: 160–201, 663–857 | settings window | select (audio-input-device) (part) |
| `settings-audio` | 1280×800 | two lines: 160–225, 625–896 | settings window | select (audio-input-device) (part) |
| `settings-audio` | 800×600 | one line: 160–201, 423–617 | settings window | select (audio-input-device) (part) |
| `settings-audio` | 800×600 | two lines: 160–225, 385–656 | settings window | select (audio-input-device) (part) |
| `settings-keybinds` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-keybinds` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-keybinds` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-keybinds` | 800×600 | two lines: 160–225, 385–656 | settings window | nothing |
| `settings-network` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-network` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-network` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-network` | 800×600 | two lines: 160–225, 385–656 | settings window | button “Change…” (part) |
| `settings-codecs` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-codecs` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-codecs` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-codecs` | 800×600 | two lines: 160–225, 385–656 | settings window | nothing |
| `settings-about` | 1280×800 | one line: 160–201, 663–857 | settings window | nothing |
| `settings-about` | 1280×800 | two lines: 160–225, 625–896 | settings window | nothing |
| `settings-about` | 800×600 | one line: 160–201, 423–617 | settings window | nothing |
| `settings-about` | 800×600 | two lines: 160–225, 385–656 | settings window | nothing |
| `passphrase-setup` | 1280×800 | one line: 160–201, 663–857 | dialog | nothing |
| `passphrase-setup` | 1280×800 | two lines: 160–225, 625–896 | dialog | nothing |
| `passphrase-setup` | 800×600 | one line: 160–201, 423–617 | dialog | nothing |
| `passphrase-setup` | 800×600 | two lines: 160–225, 385–656 | dialog | nothing |
| `passphrase-unlock` | 1280×800 | one line: 160–201, 663–857 | dialog | nothing |
| `passphrase-unlock` | 1280×800 | two lines: 160–225, 625–896 | dialog | nothing |
| `passphrase-unlock` | 800×600 | one line: 160–201, 423–617 | dialog | nothing |
| `passphrase-unlock` | 800×600 | two lines: 160–225, 385–656 | dialog | nothing |
| `rename-modal` | 1280×800 | one line: 160–201, 663–857 | dialog | nothing |
| `rename-modal` | 1280×800 | two lines: 160–225, 625–896 | dialog | nothing |
| `rename-modal` | 800×600 | one line: 160–201, 423–617 | dialog | nothing |
| `rename-modal` | 800×600 | two lines: 160–225, 385–656 | dialog | nothing |
| `password-modal` | 1280×800 | one line: 160–201, 663–857 | dialog | nothing |
| `password-modal` | 1280×800 | two lines: 160–225, 625–896 | dialog | nothing |
| `password-modal` | 800×600 | one line: 160–201, 423–617 | dialog | nothing |
| `password-modal` | 800×600 | two lines: 160–225, 385–656 | dialog | nothing |
| `server-settings-overview` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `server-settings-overview` | 1280×800 | two lines: 160–225, 495–766 | settings window | nothing |
| `server-settings-overview` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `server-settings-overview` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `transfer-ownership` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `transfer-ownership` | 1280×800 | two lines: 160–225, 495–766 | settings window | nothing |
| `transfer-ownership` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `transfer-ownership` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `server-settings-members` | 1280×800 | one line: 160–201, 533–727 | settings window | field (members-search) (part), select (members-role-filter) (part) |
| `server-settings-members` | 1280×800 | two lines: 160–225, 495–766 | settings window | field (members-search) (part), select (members-role-filter) (part) |
| `server-settings-members` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `server-settings-members` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `server-settings-roles` | 1280×800 | one line: 160–201, 533–727 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display] (part), [role-section:Permissions] (part) |
| `server-settings-roles` | 1280×800 | two lines: 160–225, 495–766 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] |
| `server-settings-roles` | 800×600 | one line: 160–201, 293–487 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] (part) |
| `server-settings-roles` | 800×600 | two lines: 160–225, 255–526 | settings window | [role-row:2] (part), [role-row:3] (part), [role-row:5] (part), [role-section:Display], [role-section:Permissions] (part) |
| `server-settings-roles-permissions` | 1280×800 | one line: 160–201, 533–727 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display] (part), [role-section:Permissions] (part) |
| `server-settings-roles-permissions` | 1280×800 | two lines: 160–225, 495–766 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] |
| `server-settings-roles-permissions` | 800×600 | one line: 160–201, 293–487 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] (part) |
| `server-settings-roles-permissions` | 800×600 | two lines: 160–225, 255–526 | settings window | [role-row:2] (part), [role-row:3] (part), [role-row:5] (part), [role-section:Display], [role-section:Permissions] (part), field (perm-search) (part) |
| `server-settings-roles-members` | 1280×800 | one line: 160–201, 533–727 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display] (part), [role-section:Permissions] (part) |
| `server-settings-roles-members` | 1280×800 | two lines: 160–225, 495–766 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] |
| `server-settings-roles-members` | 800×600 | one line: 160–201, 293–487 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] (part) |
| `server-settings-roles-members` | 800×600 | two lines: 160–225, 255–526 | settings window | [role-row:2] (part), [role-row:3] (part), [role-row:5] (part), [role-section:Display], [role-section:Permissions] (part), field (holders-search) (part) |
| `server-settings-bans` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `server-settings-bans` | 1280×800 | two lines: 160–225, 495–766 | settings window | nothing |
| `server-settings-bans` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `server-settings-bans` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `server-settings-audit-log` | 1280×800 | one line: 160–201, 533–727 | settings window | field (audit-search) (part) |
| `server-settings-audit-log` | 1280×800 | two lines: 160–225, 495–766 | settings window | field (audit-search) (part) |
| `server-settings-audit-log` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `server-settings-audit-log` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `server-settings-storage` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `server-settings-storage` | 1280×800 | two lines: 160–225, 495–766 | settings window | nothing |
| `server-settings-storage` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `server-settings-storage` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `channel-settings-overview` | 1280×800 | one line: 160–201, 533–727 | settings window | field (channel-name) (part) |
| `channel-settings-overview` | 1280×800 | two lines: 160–225, 495–766 | settings window | field (channel-name) (part) |
| `channel-settings-overview` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `channel-settings-overview` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `channel-settings-overview-voice` | 1280×800 | one line: 160–201, 533–727 | settings window | field (channel-name) (part) |
| `channel-settings-overview-voice` | 1280×800 | two lines: 160–225, 495–766 | settings window | field (channel-name) (part) |
| `channel-settings-overview-voice` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `channel-settings-overview-voice` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `channel-settings-overview-category` | 1280×800 | one line: 160–201, 533–727 | settings window | field (channel-name) (part) |
| `channel-settings-overview-category` | 1280×800 | two lines: 160–225, 495–766 | settings window | field (channel-name) (part) |
| `channel-settings-overview-category` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `channel-settings-overview-category` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `channel-settings-permissions` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `channel-settings-permissions` | 1280×800 | two lines: 160–225, 495–766 | settings window | [perm-add-target] (part) |
| `channel-settings-permissions` | 800×600 | one line: 160–201, 293–487 | settings window | [perm-add-target] (part) |
| `channel-settings-permissions` | 800×600 | two lines: 160–225, 255–526 | settings window | [perm-add-target] |
| `channel-settings-retention` | 1280×800 | one line: 160–201, 533–727 | settings window | nothing |
| `channel-settings-retention` | 1280×800 | two lines: 160–225, 495–766 | settings window | nothing |
| `channel-settings-retention` | 800×600 | one line: 160–201, 293–487 | settings window | nothing |
| `channel-settings-retention` | 800×600 | two lines: 160–225, 255–526 | settings window | nothing |
| `color-picker` | 1280×800 | one line: 160–201, 533–727 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display] (part), [role-section:Permissions] (part) |
| `color-picker` | 1280×800 | two lines: 160–225, 495–766 | settings window | [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] |
| `color-picker` | 800×600 | one line: 160–201, 293–487 | settings window | [color-field] (part), [role-row:2] (part), [role-row:3] (part), [role-section:Display], [role-section:Permissions] (part) |
| `color-picker` | 800×600 | two lines: 160–225, 255–526 | settings window | [color-field] (part), [role-row:2] (part), [role-row:3] (part), [role-row:5] (part), [role-section:Display], [role-section:Permissions] (part) |
| `picture-editor-avatar` | 1280×800 | one line: 47–88, 543–737 | window | nothing |
| `picture-editor-avatar` | 1280×800 | two lines: 47–112, 505–776 | window | nothing |
| `picture-editor-avatar` | 800×600 | one line: 47–88, 303–497 | window | nothing |
| `picture-editor-avatar` | 800×600 | two lines: 47–112, 265–536 | window | nothing |
| `picture-editor-server` | 1280×800 | one line: 47–88, 543–737 | window | nothing |
| `picture-editor-server` | 1280×800 | two lines: 47–112, 505–776 | window | nothing |
| `picture-editor-server` | 800×600 | one line: 47–88, 303–497 | window | nothing |
| `picture-editor-server` | 800×600 | two lines: 47–112, 265–536 | window | nothing |
| `nickname-modal` | 1280×800 | one line: 160–201, 533–727 | dialog | nothing |
| `nickname-modal` | 1280×800 | two lines: 160–225, 495–766 | dialog | nothing |
| `nickname-modal` | 800×600 | one line: 160–201, 293–487 | dialog | nothing |
| `nickname-modal` | 800×600 | two lines: 160–225, 255–526 | dialog | nothing |
| `ban-modal` | 1280×800 | one line: 160–201, 533–727 | dialog | nothing |
| `ban-modal` | 1280×800 | two lines: 160–225, 495–766 | dialog | nothing |
| `ban-modal` | 800×600 | one line: 160–201, 293–487 | dialog | nothing |
| `ban-modal` | 800×600 | two lines: 160–225, 255–526 | dialog | nothing |
| `custom-status` | 1280×800 | one line: 160–201, 663–857 | dialog | nothing |
| `custom-status` | 1280×800 | two lines: 160–225, 625–896 | dialog | nothing |
| `custom-status` | 800×600 | one line: 160–201, 423–617 | dialog | nothing |
| `custom-status` | 800×600 | two lines: 160–225, 385–656 | dialog | nothing |
| `profile-modal` | 1280×800 | one line: 160–201, 533–727 | window | nothing |
| `profile-modal` | 1280×800 | two lines: 160–225, 495–766 | window | nothing |
| `profile-modal` | 800×600 | one line: 160–201, 293–487 | window | [profile-remove] (part) |
| `profile-modal` | 800×600 | two lines: 160–225, 255–526 | window | [profile-remove] (part) |
| `go-live` | 1280×800 | one line: 160–201, 663–857 | Go Live | [go-live-options] (part) |
| `go-live` | 1280×800 | two lines: 160–225, 625–896 | Go Live | [go-live-close] (part), [go-live-options] (part) |
| `go-live` | 800×600 | one line: 160–201, 423–617 | Go Live | nothing |
| `go-live` | 800×600 | two lines: 160–225, 385–656 | Go Live | [preset:sharp] (part), [preset:smooth] (part) |
| `go-live-advanced` | 1280×800 | one line: 160–201, 663–857 | Go Live | [go-live-options] (part) |
| `go-live-advanced` | 1280×800 | two lines: 160–225, 625–896 | Go Live | [go-live-options] (part) |
| `go-live-advanced` | 800×600 | one line: 160–201, 423–617 | Go Live | nothing |
| `go-live-advanced` | 800×600 | two lines: 160–225, 385–656 | Go Live | [preset:sharp] (part), [preset:smooth] (part) |
| `join-dialog-resolved` | 1280×800 | one line: 160–201, 533–727 | window | nothing |
| `join-dialog-resolved` | 1280×800 | two lines: 160–225, 495–766 | window | nothing |
| `join-dialog-resolved` | 800×600 | one line: 160–201, 293–487 | window | nothing |
| `join-dialog-resolved` | 800×600 | two lines: 160–225, 255–526 | window | nothing |
| `kit-dialogs` | 1280×800 | one line: 47–88, 543–737 | dialog | nothing |
| `kit-dialogs` | 1280×800 | two lines: 47–112, 505–776 | dialog | nothing |
| `kit-dialogs` | 800×600 | one line: 47–88, 303–497 | dialog | nothing |
| `kit-dialogs` | 800×600 | two lines: 47–112, 265–536 | dialog | nothing |

57 of 172 toast placements lie over at least one control.
