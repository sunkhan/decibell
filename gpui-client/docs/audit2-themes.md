# Audit 2, the capture set: the four themes by eye

2026-12-04, `wip/fix2-captures` (the `gpui-client` head after `wip/fix2-conn-2` landed). The set is
[`captures.md`](captures.md): 23 screens (the old 15, a voice channel with two streams and people in the unified
grid and with two posters, the spatial stage, Settings → Audio in three screenfuls, a toast of each severity over
the main view and over the Go Live dialog) in Pure Black, Pure Black (OLED), Nocturne and Matinee, 92 native
captures, and Nocturne and Matinee beside Electron 0.9.4 for the 18 screens it has (36 pairs). Every capture was
opened and looked at, at full size, the native ones in each theme and the pairs side by side; the five screens
the fixes touched were looked at again after them (before / after strips in `captures/fixes/`). Paths are from
`gpui-client/crates/` unless they start with `R/` (`electron-client/src/`).

Severity as in audits A–D: S1 breaks a feature, S2 a user notices it often, S3 visible and wrong but minor,
S4 cosmetic or a question. Kind: `bug` (ours), `both` (Electron 0.9.4 has it too, in its own code), `differs`
(from Electron, not recorded), `question` (the owner's intent), `capture` (the set's tooling, not the product).

## Summary

**14 findings**: 5 fixed (T-1 to T-5), 9 for the owner. By severity: S3 9, S4 5. Nothing unreadable in any theme;
no colour of another theme on any screen (checked by `tests/theme_screens.rs` too, below); the low-contrast
spots are T-6 to T-8, all the same in Electron's Nocturne / Matinee.

| id | kind | sev | capture, place | what is wrong | evidence | outcome |
|---|---|---|---|---|---|---|
| T-1 | bug | S3 | `main-home`, `dm-plain`, `call-stage` (every theme), the DM list | The unread count sat on the avatar's **bottom**-right corner, over the status dot, where Electron puts it on the top-right (`-top-1 -right-1`). The badge was the child of an unpositioned tooltip wrapper and Taffy places an absolute box against its direct parent: the wrapper lay under the avatar. Since 2026-11-26 (`53507802`), in the old set too. | `decibell-shell/src/dm_rows.rs:231-239` before the fix | **Fixed: gpui-client shell: the DM row's unread count at the avatar's top-right, clear of the status dot (audit2-themes T-1)** |
| T-2 | bug | S3 | `voice-focus`, `voice-stage-live`, `voice-stage-streams` (every theme), the user panel | "2 streams" wrapped onto two lines in its chip: the native-only Spatial Audio button in the session row leaves less room than Electron's row, and the chip was allowed to shrink. Now the chip and the Studio badge keep their width and the channel name truncates ("Loun…" in the fixture): at the sidebar's 240 px the row can't hold all of mic, name, chip, Spatial Audio and latency; which of them should give way is the owner's (the button is his). | `decibell-shell/src/user_panel.rs` session row; `R/features/channels/UserPanel.tsx:138-153` | **Fixed: gpui-client shell: the user panel's stream count stays on one line (audit2-themes T-2)** |
| T-3 | bug | S3 | `voice-spatial` (every theme), the stage | The spatial stage labelled bob "bob" while his tile, the channel list and the member list say "Bobby", his nickname in Daily Gaming (CLAUDE.md: nicknames at every server name). Native-only feature: a defect fixed, nothing redesigned. | `decibell-voice/src/spatial.rs` `connected_peers` used `user_name`, the tiles `display_name` (`tiles.rs:120`) | **Fixed: gpui-client voice: the spatial stage names people by their server nickname, as the tiles beside it do (audit2-themes T-3)** |
| T-4 | capture | S3 | `dm-plain` (every theme), the DM header | No "Unencrypted" chip and no "Messages with bob aren't encrypted yet" notice, which Electron's pair and the app (self-test `dm-e2ee`) show: opening the conversation asks for the peer's state again (`PeerInfos::ask_again`), which dropped the fixture's answer, and a capture has no core to answer. The old set had the same gap. | `decibell-home/src/dm/conversation.rs:178`, `e2ee.rs` `ask_again` | **Fixed: Captures: … a screen's peer answer kept when its conversation opens (audit2-themes T-4, T-5)** (a seeded answer survives `ask_again`; the app never seeds) |
| T-5 | capture | S4 | `settings-appearance` (Pure Black (OLED), Nocturne, Matinee) | The Pure Black card was marked selected in every theme's capture: the capture tool set the drawn theme but not the settings' theme, which the cards read. | `decibell-app/src/bin/capture.rs` theme loop | **Fixed: Captures: … a capture's settings name its theme (audit2-themes T-4, T-5)** |
| T-6 | both | S3 | `settings-appearance` and `settings-audio-processing`, Matinee | Controls without a visible track: the Text size and List density sliders' track is `--color-bg-lighter` #efedf3 on the pane's #f1eff5 (1.02:1), so only the thumb shows; the Voice Activity Threshold bar in automatic mode is the same colour on a white card (1.13:1) and reads as empty space. The dark themes' `bg-lighter` is lighter than their surfaces, so the track shows there. Electron uses the same token (`bg-bg-lighter`) and looks the same. A token for tracks that holds in the light theme is a small change but alters a paired theme's look: the owner's call. | `decibell-ui/src/slider.rs:198`, `decibell-settings/src/tabs/audio.rs` (`audio-threshold-bar`, `bg_lighter`); `R/features/settings/tabs/AppearanceTab.tsx:249` | **Fixed** (owner decision a22 T-6: native `MATINEE_TRACK` `#d6d2de` via `ThemeId::track()` / `Theme::color_track` on sliders, threshold bar, and audio attachment seek/volume tracks; dark themes unchanged) |
| T-7 | both | S3 | `voice-focus`, `voice-stage-streams` (Matinee; Pure Black faintly) | A watched stream that has no picture yet shows its spinner in the accent colour on the video's black: Matinee's #6e3685 is 2.5:1 there and nearly invisible at a glance. The video area is black in every theme, so a light theme's dark accent loses. Electron the same. | `decibell-voice/src/focus.rs:688`, `tiles.rs:414` (`Spinner … color(theme.color_accent)`) | open (owner) |
| T-8 | both | S3 | `call-stage` (Pure Black, Pure Black (OLED), Nocturne), the friends rail | Accept / Reject are white text on the success / error colour: 2.0:1 on Pure Black's #98c379, 1.9:1 on Nocturne's #65d097 (Reject 3.2:1 and 2.8:1). Matinee's darker greens pass. Electron's Nocturne is identical (`text-white`, a literal of the renderer); Pure Black's colours are new. | `decibell-home/src/friends/rail.rs:165-178` | open (owner) |
| T-9 | both | S3 | `main-server`, every voice screen (every theme), the user panel | In voice, at the default 1280 × 800, the user's own name and status in the panel are cut to "…" and "…": the leave, mic, headphones and settings buttons take the row. Electron clips them to "p" and "O". Nothing in the panel says who is signed in while in voice. | `decibell-shell/src/user_panel.rs:617-631`; `R/features/channels/UserPanel.tsx:348-355` | **Fixed** (owner decision a22 T-9: in voice or a call, the identity takes a full-width row above the four evenly spaced buttons; `theme_screens.rs` T-9 check and `voice-join` updated; before / after: [`captures/fixes/T-9.jpg`](captures/fixes/T-9.jpg)) |
| T-10 | both | S3 | `search-results` (every theme), #general and the results | Message text breaks inside words where a space was available on the line ("stream t / onight", "windo / ws"): the message style is `word-break: break-all`, mirrored from the renderer's `break-all [overflow-wrap:anywhere]`. Electron the same; not in `electron-quirks.md`. `overflow-wrap: anywhere` alone would break only words too long for a line. | `decibell-text/src/style.rs:181-183` (`Wrapping::MESSAGE`); `R/features/chat/MessageBubble.tsx:394` | **Fixed** (owner decision a22 T-10: `Wrapping::MESSAGE` uses normal word breaking with `OverflowWrap::Anywhere`; fingerprints and the fidelity `body` corpus keep `Wrapping::BREAK_ALL`) |
| T-11 | both | S4 | `auth`, `auth-register` (every theme), bottom right | The sign-in page's corner reads "Decibell 0.6.8" in a 0.9.x client: the renderer prints that literal and the native client mirrors it on purpose. Not in `electron-quirks.md`. | `decibell-shell/src/auth.rs:93-95` | **Fixed** (owner decision a22 T-11: injected `AppVersion` from `decibell_app::VERSION`, fixture `"0.1.0"`, unit test and `shell-signout` check) |
| T-12 | question | S4 | `toasts-main`, `toasts-dialog`, Nocturne | An info toast is drawn in the theme's bright accent: in Nocturne that is gold (#efd093) beside the warning's orange (#f7a062), so the two severities differ only by their glyph (i / !). In the other themes info is blue or purple. | `decibell-ui/src/toast.rs:326` | **Fixed** (owner decision a22 T-12: `NOCTURNE_INFO` lilac `#bdbcfd` via `ThemeId::info()` / `Theme::color_info`, unit test `info_is_apart_from_warning`) |
| T-13 | question | S4 | every screen, Pure Black against Pure Black (OLED) | The two Pure Black themes are hard to tell apart in any capture, and where they differ the OLED one is the less black: its raised surfaces are lighter (cards #0f1117 against #0a0b0f, sidebars #090a0d against #060608), its canvases are black in both. Intended? | `decibell-theme/src/native.rs:233-245, 399-406` | open (owner) |
| T-14 | differs | S4 | `settings-appearance`, Nocturne and Matinee pairs, the theme cards | The DARK / LIGHT badge sits at the card's right edge here and right after the name in Electron. Electron's row has `justify-between` too, yet Chromium draws the badge after the name: the row inside the card's `<button>` evidently isn't stretched to the card's width. Not recorded. | `decibell-settings/src/tabs/appearance.rs` name row; `R/features/settings/tabs/AppearanceTab.tsx:406-412` | **Fixed (removed)** (owner decision a22 T-14: all mode badges removed from theme cards) |

## Seen and recorded elsewhere (no finding)

- **Toasts over dialogs** (`toasts-dialog`): the stack covers the Go Live dialog's header, its source card, two
  presets and the top of the options panel; the owner's open question A-2 / D-21 (`docs/toast-coverage.md`).
- **People hidden when streams fill the grid** (C-1): not visible in this set (two streams and nine people
  all fit at 1280 × 800).
- **The voice view against Electron's**: the unified grid, no filmstrip under a focused stream, Spatial Audio and
  Stop watching in the dock (`docs/FEATURES.md` "Voice view", 7.13); the Audio tab's new controls (FEATURES
  "Settings → Audio", "Input modes", 7.12–7.17); four theme cards (CLAUDE.md).
- **Fixture gaps** the pairs share: #general's history and three pictures never arrive (empty pane, empty
  frames); "Call · perf2" against Electron's uid (quirk 71); the unread DM tile kept because a capture's window
  is never focused (CLAUDE.md, DM read rule).
- Twemoji's dark game controller (🎮) is dim on the dark themes: Twemoji's own colours, as in Electron.

## The check: `tests/theme_screens.rs`

The brief asked for a test that every screen draws in each theme "without a missing-token fallback colour, if the
theme code can report one". It can't: a theme is one complete `Palette` struct, and `decibell-theme`'s
`every_theme_resolves_every_field` already proves every theme sets every token. What the theme code can't see is
a colour written into a view by hand, so the test (`decibell-app`, `--features capture`, GPUI's headless renderer)
draws each of the 23 screens in each theme and asserts:

- no two themes give the same picture of a screen (the theme reaches it);
- where no dialog dims the window (14 screens): the title bar is the theme's `--color-bg-titlebar`, and at most
  200 px have the exact colour of a `--color-bg-*` that only another theme family uses (black and white, drawn by
  video and letter avatars in every theme, aside). Today: 0 px everywhere but `toasts-main` in Matinee (2 px of
  anti-aliasing). Dimmed screens are left out because a scrim's blends land on other themes' exact colours (a
  Nocturne backdrop over its sidebar makes Pure Black's #060608);
- T-1 to T-4, through probes: each fails with its fix reverted (run 2026-12-04: "dm-row-unread:7 … not on the
  top-right corner", "the stream count is … 57px × 34px: on more than one line", bob's node `Some("bob")`,
  the encryption chip `None`).
