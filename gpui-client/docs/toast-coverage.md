# What a toast covers (audit 2, D-21: measured for the owner's decision)

Toasts are drawn above every layer (`TOAST_PRIORITY`), centred, `TOAST_TOP_OFFSET` = 158 px below the visible
window's top. Where they go is the owner's decision (D-21 / A-2); nothing was moved. This page measures what they
lie over, so he can choose with facts.

**Method** (`crates/decibell-app/tests/toast_coverage.rs`, `--features capture`, 2026-12-04, Pure Black, scale 1):
every dialog and settings tab with a screen in the registry, opened as `decibell-capture` opens it (the fixture, the
app's root with its toast stack) at the 1280 × 800 default and the 800 × 600 minimum; one toast at a time, its
entrance finished: a one-line, title-only toast ("Encryption unlocked", success) and a two-line one ("New sign-in to
your account" / "Linux · Decibell 0.9.4 · 127.0.0.1", warning, as central's sign-in notice reads). The toast's
drawn bounds come from its probe; the controls' from the census of the kit's controls (buttons, icon buttons,
links, switches, checkboxes, segments, selects, fields, sliders, settings tabs: `decibell_harness::probes::control`)
plus every element a feature probes for its self-tests (links, rows, tabs, tiles: shown as `[probe]`). Only
controls inside the screen's dialog card or settings window count ("Inside"); "window" means the dialog is not a
kit dialog card (Go Live, the profile screen, the join dialog), and items listed there may lie under the dialog
itself (`[participant-tile:6]`, `[member-list]`). In `rename-modal` / `password-modal` at 800 × 600 the two
Account links listed are the page's behind the modal (inside the card's rectangle, under its backdrop). "(part)"
= the toast covers part of it; no mark = all of it.

**Sizes** (drawn): a title-only toast is 41 px tall (one line: 159–200 px from the visible top) and as wide as its
title (194 px for "Encryption unlocked"); with a body line it is 65 px tall (159–224) and 272 px wide here (up to
440). `kit-toast-input` reads the same in the real window: 158 px down, centred.

**Summary**: 53 of 156 placements lie over at least one control. Every settings window keeps its ✕ (top right) and
its tabs clear at both sizes; what is covered is the first row of a tab's content: Settings → Account's card (at
800 × 600 the two-line toast covers part of "Change username" and "Change password"), Appearance's first two theme
cards, Audio's input-device select, Server Settings → Members' search and role filter, Roles' list and section
tabs, Audit Log's search, Channel Settings → Overview's name field, Permissions' "add" target; Go Live's options
and (two-line, 1280 × 800) part of its ✕. No control of the kit's own dialogs (passphrase, rename, password, nickname, ban, the
confirmation, custom status, the picture editor) is under a toast at either size. A toast blocks
the clicks it covers (`occlude`) until it is closed or times out (5 s, 20 s for "New sign-in").

| Screen | Window | Toast (top–bottom, left–right, px from the window's top-left) | Inside | Controls it lies over |
|---|---|---|---|---|
| `settings-account` | 1280×800 | one line: 159–200, 543–737 | settings window | [account-card] (part) |
| `settings-account` | 1280×800 | two lines: 159–224, 504–776 | settings window | [account-card] (part) |
| `settings-account` | 800×600 | one line: 159–200, 303–497 | settings window | [account-card] (part) |
| `settings-account` | 800×600 | two lines: 159–224, 264–536 | settings window | [account-rename] (part), [account-password] (part), [account-card] (part) |
| `settings-devices` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-devices` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-devices` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-devices` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-appearance` | 1280×800 | one line: 159–200, 543–737 | settings window | [theme-card:pure-black] (part) |
| `settings-appearance` | 1280×800 | two lines: 159–224, 504–776 | settings window | [theme-card:pure-black] (part), [theme-card:pure-black-oled] (part) |
| `settings-appearance` | 800×600 | one line: 159–200, 303–497 | settings window | [theme-card:pure-black] (part), [theme-card:pure-black-oled] (part) |
| `settings-appearance` | 800×600 | two lines: 159–224, 264–536 | settings window | [theme-card:pure-black] (part), [theme-card:pure-black-oled] (part) |
| `settings-privacy` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-privacy` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-privacy` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-privacy` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-privacy-locked` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-privacy-locked` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-privacy-locked` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-privacy-locked` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-audio` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-audio` | 1280×800 | two lines: 159–224, 504–776 | settings window | select (audio-input-device) (part) |
| `settings-audio` | 800×600 | one line: 159–200, 303–497 | settings window | select (audio-input-device) (part) |
| `settings-audio` | 800×600 | two lines: 159–224, 264–536 | settings window | select (audio-input-device) (part) |
| `settings-keybinds` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-keybinds` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-keybinds` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-keybinds` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-network` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-network` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-network` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-network` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-codecs` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-codecs` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-codecs` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-codecs` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `settings-about` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `settings-about` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `settings-about` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `settings-about` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `passphrase-setup` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `passphrase-setup` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `passphrase-setup` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `passphrase-setup` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |
| `passphrase-unlock` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `passphrase-unlock` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `passphrase-unlock` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `passphrase-unlock` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |
| `rename-modal` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `rename-modal` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `rename-modal` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `rename-modal` | 800×600 | two lines: 159–224, 264–536 | dialog | [account-password] (part), [account-rename] (part) |
| `password-modal` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `password-modal` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `password-modal` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `password-modal` | 800×600 | two lines: 159–224, 264–536 | dialog | [account-password] (part), [account-rename] (part) |
| `server-settings-overview` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `server-settings-overview` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `server-settings-overview` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `server-settings-overview` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `transfer-ownership` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `transfer-ownership` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `transfer-ownership` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `transfer-ownership` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `server-settings-members` | 1280×800 | one line: 159–200, 543–737 | settings window | field (members-search) (part), select (members-role-filter) (part) |
| `server-settings-members` | 1280×800 | two lines: 159–224, 504–776 | settings window | field (members-search) (part), select (members-role-filter) (part) |
| `server-settings-members` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `server-settings-members` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `server-settings-roles` | 1280×800 | one line: 159–200, 543–737 | settings window | [role-section:Display] (part), [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles` | 1280×800 | two lines: 159–224, 504–776 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-roles` | 800×600 | one line: 159–200, 303–497 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles` | 800×600 | two lines: 159–224, 264–536 | settings window | [role-section:Display], [role-row:5] (part), [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-roles-permissions` | 1280×800 | one line: 159–200, 543–737 | settings window | [role-section:Display] (part), [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles-permissions` | 1280×800 | two lines: 159–224, 504–776 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-roles-permissions` | 800×600 | one line: 159–200, 303–497 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles-permissions` | 800×600 | two lines: 159–224, 264–536 | settings window | field (perm-search) (part), [role-section:Display], [role-row:5] (part), [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-roles-members` | 1280×800 | one line: 159–200, 543–737 | settings window | [role-section:Display] (part), [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles-members` | 1280×800 | two lines: 159–224, 504–776 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-roles-members` | 800×600 | one line: 159–200, 303–497 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `server-settings-roles-members` | 800×600 | two lines: 159–224, 264–536 | settings window | field (holders-search) (part), [role-section:Display], [role-row:5] (part), [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `server-settings-bans` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `server-settings-bans` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `server-settings-bans` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `server-settings-bans` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `server-settings-audit-log` | 1280×800 | one line: 159–200, 543–737 | settings window | field (audit-search) (part) |
| `server-settings-audit-log` | 1280×800 | two lines: 159–224, 504–776 | settings window | field (audit-search) (part) |
| `server-settings-audit-log` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `server-settings-audit-log` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `server-settings-storage` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `server-settings-storage` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `server-settings-storage` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `server-settings-storage` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `channel-settings-overview` | 1280×800 | one line: 159–200, 543–737 | settings window | field (channel-name) (part) |
| `channel-settings-overview` | 1280×800 | two lines: 159–224, 504–776 | settings window | field (channel-name) (part) |
| `channel-settings-overview` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `channel-settings-overview` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `channel-settings-overview-voice` | 1280×800 | one line: 159–200, 543–737 | settings window | field (channel-name) (part) |
| `channel-settings-overview-voice` | 1280×800 | two lines: 159–224, 504–776 | settings window | field (channel-name) (part) |
| `channel-settings-overview-voice` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `channel-settings-overview-voice` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `channel-settings-overview-category` | 1280×800 | one line: 159–200, 543–737 | settings window | field (channel-name) (part) |
| `channel-settings-overview-category` | 1280×800 | two lines: 159–224, 504–776 | settings window | field (channel-name) (part) |
| `channel-settings-overview-category` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `channel-settings-overview-category` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `channel-settings-permissions` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `channel-settings-permissions` | 1280×800 | two lines: 159–224, 504–776 | settings window | [perm-add-target] (part) |
| `channel-settings-permissions` | 800×600 | one line: 159–200, 303–497 | settings window | [perm-add-target] (part) |
| `channel-settings-permissions` | 800×600 | two lines: 159–224, 264–536 | settings window | [perm-add-target] |
| `channel-settings-retention` | 1280×800 | one line: 159–200, 543–737 | settings window | nothing |
| `channel-settings-retention` | 1280×800 | two lines: 159–224, 504–776 | settings window | nothing |
| `channel-settings-retention` | 800×600 | one line: 159–200, 303–497 | settings window | nothing |
| `channel-settings-retention` | 800×600 | two lines: 159–224, 264–536 | settings window | nothing |
| `color-picker` | 1280×800 | one line: 159–200, 543–737 | settings window | [role-section:Display] (part), [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part) |
| `color-picker` | 1280×800 | two lines: 159–224, 504–776 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions], [role-row:2] (part) |
| `color-picker` | 800×600 | one line: 159–200, 303–497 | settings window | [role-section:Display], [role-row:3] (part), [role-section:Permissions] (part), [role-row:2] (part), [color-field] (part) |
| `color-picker` | 800×600 | two lines: 159–224, 264–536 | settings window | [role-section:Display], [role-row:5] (part), [role-row:3] (part), [role-section:Permissions], [role-row:2] (part), [color-field] (part) |
| `picture-editor-avatar` | 1280×800 | one line: 159–200, 543–737 | window | nothing |
| `picture-editor-avatar` | 1280×800 | two lines: 159–224, 504–776 | window | nothing |
| `picture-editor-avatar` | 800×600 | one line: 159–200, 303–497 | window | nothing |
| `picture-editor-avatar` | 800×600 | two lines: 159–224, 264–536 | window | nothing |
| `picture-editor-server` | 1280×800 | one line: 159–200, 543–737 | window | nothing |
| `picture-editor-server` | 1280×800 | two lines: 159–224, 504–776 | window | nothing |
| `picture-editor-server` | 800×600 | one line: 159–200, 303–497 | window | nothing |
| `picture-editor-server` | 800×600 | two lines: 159–224, 264–536 | window | nothing |
| `nickname-modal` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `nickname-modal` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `nickname-modal` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `nickname-modal` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |
| `ban-modal` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `ban-modal` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `ban-modal` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `ban-modal` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |
| `custom-status` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `custom-status` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `custom-status` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `custom-status` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |
| `profile-modal` | 1280×800 | one line: 159–200, 543–737 | window | nothing |
| `profile-modal` | 1280×800 | two lines: 159–224, 504–776 | window | nothing |
| `profile-modal` | 800×600 | one line: 159–200, 303–497 | window | [profile-remove] (part) |
| `profile-modal` | 800×600 | two lines: 159–224, 264–536 | window | [profile-remove] (part), [member-list] (part) |
| `go-live` | 1280×800 | one line: 159–200, 543–737 | window | [go-live-options] (part) |
| `go-live` | 1280×800 | two lines: 159–224, 504–776 | window | [go-live-options] (part), [go-live-close] (part) |
| `go-live` | 800×600 | one line: 159–200, 303–497 | window | [participant-tile:6] (part) |
| `go-live` | 800×600 | two lines: 159–224, 264–536 | window | [participant-tile:6] (part), [preset:sharp] (part), [preset:smooth] (part) |
| `go-live-advanced` | 1280×800 | one line: 159–200, 543–737 | window | [go-live-options] (part) |
| `go-live-advanced` | 1280×800 | two lines: 159–224, 504–776 | window | [go-live-options] (part) |
| `go-live-advanced` | 800×600 | one line: 159–200, 303–497 | window | [participant-tile:6] (part) |
| `go-live-advanced` | 800×600 | two lines: 159–224, 264–536 | window | [participant-tile:6] (part), [preset:sharp] (part), [preset:smooth] (part) |
| `join-dialog-resolved` | 1280×800 | one line: 159–200, 543–737 | window | nothing |
| `join-dialog-resolved` | 1280×800 | two lines: 159–224, 504–776 | window | nothing |
| `join-dialog-resolved` | 800×600 | one line: 159–200, 303–497 | window | nothing |
| `join-dialog-resolved` | 800×600 | two lines: 159–224, 264–536 | window | [member-list] (part) |
| `kit-dialogs` | 1280×800 | one line: 159–200, 543–737 | dialog | nothing |
| `kit-dialogs` | 1280×800 | two lines: 159–224, 504–776 | dialog | nothing |
| `kit-dialogs` | 800×600 | one line: 159–200, 303–497 | dialog | nothing |
| `kit-dialogs` | 800×600 | two lines: 159–224, 264–536 | dialog | nothing |

53 of 156 toast placements lie over at least one control.
