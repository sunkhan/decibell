# The capture set: four themes, Nocturne and Matinee beside Electron's

The native client's main screens in its four themes (Pure Black, the default; Pure Black (OLED); Nocturne;
Matinee), retaken 2026-12-06 from `wip/captures` (the `gpui-client` head `dcc29b87`, after the owner's decisions of
2026-12-05 were built, with this set's own changes: the toast sample and three new screens, below). The set before
it was taken 2026-12-04. Nocturne and Matinee stand beside the released Electron 0.9.4's own components drawn from
the same content; the Pure Black pair has no Electron counterpart and stands alone. What was wrong by eye is
[`audit2-themes.md`](audit2-themes.md) (T-1 to T-14); what the owner then decided is
[`decisions-2026-12-05/REVIEW.md`](decisions-2026-12-05/REVIEW.md).

Each cell links one JPEG in [`captures/`](captures/): the native window's content area (1280 × 768, the title
bar left out) shown at 400 × 240, and in the paired themes the native beside Electron's at the same size when
Electron has the screen. 104 JPEGs (26 screens × 4 themes) at quality 72 (the old contact sheets' compression),
1.13 MB in all; the fixes' before / after strips in [`captures/fixes/`](captures/fixes/) add 0.34 MB. The full-size
pictures, the difference images and a page of them (`index.html`) are written by
`tools/electron-captures/final-set.sh` to `~/.cache/decibell-dev/captures/final/`; they are not committed.

## What changed since 2026-12-04

Each line is a decision that shows in the pictures, with the screens it shows in.

- **T-9 (a22)**: in a voice channel or call the user panel has two rows, your name and status above the four
  buttons: `main-server`, `main-sign-in-banner`, `toasts-main`, `search-results`, every `voice-*`, `call-stage`,
  and behind the dialogs of `server-settings-*`.
- **T-12 (a22)**: Nocturne's info toast is lilac, apart from the warning's orange: `toasts-main`, `toasts-dialog`.
- **T-14 (a22)**: the theme cards have no DARK / LIGHT / OLED badges: `settings-appearance`.
- **T-6 (a22)**: Matinee's slider and meter tracks have their own colour: `settings-appearance`, `settings-audio`,
  `settings-audio-processing`, `go-live-4k120` (Matinee).
- **T-11 (a22)**: the sign-in page gives the running client's version, 0.9.4 (Electron's page prints its literal
  0.6.8): `auth`, `auth-register`.
- **T-10 (a22)**: message text breaks between words, a long word only inside itself; Electron's page breaks
  "windo / ws" mid-word: `search-results`.
- **a1**: toasts sit over the middle view, and a new sign-in is a banner across the top, never a toast:
  `toasts-main`, `toasts-dialog`, `main-sign-in-banner` (new).
- **a2**: the voice grid keeps one tile for people and puts the streams that don't fit in "+N streams":
  `voice-stage-more-streams` (new). The other voice screens fit everyone and look as before.
- **a12**: Go Live warns under the frame rate when Source at 120 fps may not keep up: `go-live-4k120` (new).
- **The toast sample** (this set): the toast screens drew a warning "New sign-in to your account" with a "Review
  devices" action, which is a banner since a1, an error and an info toast ("A new version is ready" · Restart) the
  client never raises. Each sample is now a toast the client raises, in its words: "Message not sent" (a send the
  server didn't confirm), "Encryption keys changed" (bob's), "Missed call" (perf2), "Encryption unlocked". No
  toast of the client carries an action today, so none in the pictures does.

| Screen | What it shows | Pure Black | Pure Black (OLED) | Nocturne | Matinee |
|---|---|---|---|---|---|
| `auth` | the sign-in page, nothing typed | [native](captures/auth-pure-black.jpg) | [native](captures/auth-pure-black-oled.jpg) | [native · Electron](captures/auth-nocturne.jpg) | [native · Electron](captures/auth-matinee.jpg) |
| `auth-register` | the sign-up page | [native](captures/auth-register-pure-black.jpg) | [native](captures/auth-register-pure-black-oled.jpg) | [native · Electron](captures/auth-register-nocturne.jpg) | [native · Electron](captures/auth-register-matinee.jpg) |
| `main-home` | signed in as perf1: Home, the Friends page beside the DM list | [native](captures/main-home-pure-black.jpg) | [native](captures/main-home-pure-black-oled.jpg) | [native · Electron](captures/main-home-nocturne.jpg) | [native · Electron](captures/main-home-matinee.jpg) |
| `dm-plain` | a plaintext conversation with bob (no keys: the Unencrypted chip and notice) | [native](captures/dm-plain-pure-black.jpg) | [native](captures/dm-plain-pure-black-oled.jpg) | [native · Electron](captures/dm-plain-nocturne.jpg) | [native · Electron](captures/dm-plain-matinee.jpg) |
| `main-server` | Daily Gaming #general with the member list, in voice in Squad | [native](captures/main-server-pure-black.jpg) | [native](captures/main-server-pure-black-oled.jpg) | [native · Electron](captures/main-server-nocturne.jpg) | [native · Electron](captures/main-server-matinee.jpg) |
| `main-sign-in-banner` | `main-server` with the new sign-in banner (Windows 11 Pro · 203.0.113.4; a1, native only) | [native](captures/main-sign-in-banner-pure-black.jpg) | [native](captures/main-sign-in-banner-pure-black-oled.jpg) | [native](captures/main-sign-in-banner-nocturne.jpg) | [native](captures/main-sign-in-banner-matinee.jpg) |
| `voice-stage-4` | four people in Lounge, alice speaking | [native](captures/voice-stage-4-pure-black.jpg) | [native](captures/voice-stage-4-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-4-nocturne.jpg) | [native · Electron](captures/voice-stage-4-matinee.jpg) |
| `voice-stage-live` | two live streams nobody watches (posters) and four people in the unified grid | [native](captures/voice-stage-live-pure-black.jpg) | [native](captures/voice-stage-live-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-live-nocturne.jpg) | [native · Electron](captures/voice-stage-live-matinee.jpg) |
| `voice-stage-streams` | two streams watched and nine people in the unified grid | [native](captures/voice-stage-streams-pure-black.jpg) | [native](captures/voice-stage-streams-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-streams-nocturne.jpg) | [native · Electron](captures/voice-stage-streams-matinee.jpg) |
| `voice-stage-more-streams` | 25 people, 17 streaming: 14 stream tiles, "+3 streams" and the people's tile, "+25 more" (a2, native only) | [native](captures/voice-stage-more-streams-pure-black.jpg) | [native](captures/voice-stage-more-streams-pure-black-oled.jpg) | [native](captures/voice-stage-more-streams-nocturne.jpg) | [native](captures/voice-stage-more-streams-matinee.jpg) |
| `voice-focus` | carol's stream focused (no filmstrip since 2026-12-02) | [native](captures/voice-focus-pure-black.jpg) | [native](captures/voice-focus-pure-black-oled.jpg) | [native · Electron](captures/voice-focus-nocturne.jpg) | [native · Electron](captures/voice-focus-matinee.jpg) |
| `voice-spatial` | the 2D Spatial Audio stage over four people (native only) | [native](captures/voice-spatial-pure-black.jpg) | [native](captures/voice-spatial-pure-black-oled.jpg) | [native](captures/voice-spatial-nocturne.jpg) | [native](captures/voice-spatial-matinee.jpg) |
| `call-stage` | in a call with perf2: the stage over the DM | [native](captures/call-stage-pure-black.jpg) | [native](captures/call-stage-pure-black-oled.jpg) | [native · Electron](captures/call-stage-nocturne.jpg) | [native · Electron](captures/call-stage-matinee.jpg) |
| `go-live-4k120` | Go Live, Advanced open at Source and 120 fps: the note under the frame rate (a12, native only) | [native](captures/go-live-4k120-pure-black.jpg) | [native](captures/go-live-4k120-pure-black-oled.jpg) | [native](captures/go-live-4k120-nocturne.jpg) | [native](captures/go-live-4k120-matinee.jpg) |
| `settings-appearance` | Settings → Appearance: the four theme cards, text size, density | [native](captures/settings-appearance-pure-black.jpg) | [native](captures/settings-appearance-pure-black-oled.jpg) | [native · Electron](captures/settings-appearance-nocturne.jpg) | [native · Electron](captures/settings-appearance-matinee.jpg) |
| `settings-account` | Settings → Account | [native](captures/settings-account-pure-black.jpg) | [native](captures/settings-account-pure-black-oled.jpg) | [native · Electron](captures/settings-account-nocturne.jpg) | [native · Electron](captures/settings-account-matinee.jpg) |
| `settings-audio` | Settings → Audio, top: devices, volumes, input mode, push-to-talk sounds | [native](captures/settings-audio-pure-black.jpg) | [native](captures/settings-audio-pure-black-oled.jpg) | [native · Electron](captures/settings-audio-nocturne.jpg) | [native · Electron](captures/settings-audio-matinee.jpg) |
| `settings-audio-processing` | Settings → Audio scrolled: input sensitivity (automatic), Studio Mode, Spatial Audio, echo cancellation | [native](captures/settings-audio-processing-pure-black.jpg) | [native](captures/settings-audio-processing-pure-black-oled.jpg) | [native](captures/settings-audio-processing-nocturne.jpg) | [native](captures/settings-audio-processing-matinee.jpg) |
| `settings-audio-end` | Settings → Audio, its end: noise suppression (Standard / Enhanced), gain control, stream audio | [native](captures/settings-audio-end-pure-black.jpg) | [native](captures/settings-audio-end-pure-black-oled.jpg) | [native](captures/settings-audio-end-nocturne.jpg) | [native](captures/settings-audio-end-matinee.jpg) |
| `server-settings-overview` | Server Settings → Overview as the owner | [native](captures/server-settings-overview-pure-black.jpg) | [native](captures/server-settings-overview-pure-black-oled.jpg) | [native · Electron](captures/server-settings-overview-nocturne.jpg) | [native · Electron](captures/server-settings-overview-matinee.jpg) |
| `server-settings-roles` | Server Settings → Roles | [native](captures/server-settings-roles-pure-black.jpg) | [native](captures/server-settings-roles-pure-black-oled.jpg) | [native · Electron](captures/server-settings-roles-nocturne.jpg) | [native · Electron](captures/server-settings-roles-matinee.jpg) |
| `search-results` | "wayland": the results panel beside #general | [native](captures/search-results-pure-black.jpg) | [native](captures/search-results-pure-black-oled.jpg) | [native · Electron](captures/search-results-nocturne.jpg) | [native · Electron](captures/search-results-matinee.jpg) |
| `profile-popup` | carol's popout from the member list | [native](captures/profile-popup-pure-black.jpg) | [native](captures/profile-popup-pure-black-oled.jpg) | [native · Electron](captures/profile-popup-nocturne.jpg) | [native · Electron](captures/profile-popup-matinee.jpg) |
| `image-viewer` | the image viewer at fit over #clips | [native](captures/image-viewer-pure-black.jpg) | [native](captures/image-viewer-pure-black-oled.jpg) | [native · Electron](captures/image-viewer-nocturne.jpg) | [native · Electron](captures/image-viewer-matinee.jpg) |
| `toasts-main` | a toast of each severity, the client's own, over #general | [native](captures/toasts-main-pure-black.jpg) | [native](captures/toasts-main-pure-black-oled.jpg) | [native](captures/toasts-main-nocturne.jpg) | [native](captures/toasts-main-matinee.jpg) |
| `toasts-dialog` | the same toasts over the Go Live dialog | [native](captures/toasts-dialog-pure-black.jpg) | [native](captures/toasts-dialog-pure-black-oled.jpg) | [native](captures/toasts-dialog-nocturne.jpg) | [native](captures/toasts-dialog-matinee.jpg) |

## How the pictures are taken

- **Native**: `decibell-capture --app`, GPUI's headless test platform with the real renderer drawing into an
  offscreen texture and the bundled fonts only. No display server is involved: nothing appears on any screen
  and a sleeping display changes nothing. Every feature's panes are in the shell, as the app draws them.
- **Content**: the screens' fixtures (`crates/*/src/fixture.rs`), which mirror the local stack's seed
  (perf1 signed in, Daily Gaming, Lounge, bob / Bobby, …) without a server: the Electron pages replay the same
  fixtures, so a pair differs only where the clients do. Dates and counts are pinned to en-US on both sides,
  text is grayscale on both (`CAPTURE_GRAYSCALE_TEXT=1`). The toast screens push the four sample toasts of
  `crates/decibell-app/src/capture_screens.rs`, which also draws `main-sign-in-banner` (the model's own
  `note_sign_in`, so the banner's words are the client's); the voice fixture's streams past carol's and bob's
  (`voice-stage-more-streams` only) are everyone else in roster order, without posters.
- **Electron**: the renderer's real components (`tools/electron-captures/`, this tree's `electron-client/src`,
  which is 0.9.4's but for a few lines of the hotkey store and the keybinds tab that no screen here shows), with the
  baseline checkout's `node_modules` (`~/.cache/decibell-dev/electron-baseline`). **No Electron ran for this set**:
  every Electron half is a capture kept in `~/.cache/decibell-dev/captures/electron/` and reused (its fixtures have
  not changed in anything drawn): fifteen pages from 2026-11-29 and three (`settings-audio`, `voice-stage-live`,
  `voice-stage-streams`) from 2026-12-04, captured offscreen with Electron connected only to a private compositor
  (`kwin_wayland --virtual`). Eight screens have no Electron page: the native-only spatial stage, the Audio tab's
  lower half (native-only controls), the two toast screens (the native toasts are the owner's) and the three
  added on 2026-12-06 for decisions Electron never had (a1's banner, a2's "+N streams", a12's note).
- `tests/theme_screens.rs` (`decibell-app`, `--features capture`) draws every screen of the set in each theme:
  each theme reaches it (no two pictures alike, the theme's own title bar where no dialog dims the window),
  no surface colour of another theme where nothing dims the window, what T-1 to T-4, T-6 and T-9 fixed, and what
  the decisions put on screen: the banner's text, four toasts without an action, 14 stream tiles with "+N streams"
  and "+N more", the 120 fps note.

## Native against Electron (2026-12-06)

Percent of the 983,040 pixels of the content area that differ by more than 2 % in a channel
(`magick compare -metric AE -fuzz 2%`), the 2026-12-04 figures beside them. Every Electron half is the reused
capture of the date given.

| screen | nocturne | matinee | 2026-12-04 nocturne | 2026-12-04 matinee | Electron half |
|---|--:|--:|--:|--:|---|
| `auth` | 0.19 | 0.19 | 0.19 | 0.19 | reused, 2026-11-29 |
| `auth-register` | 0.27 | 0.27 | 0.28 | 0.27 | reused, 2026-11-29 |
| `main-home` | 0.29 | 0.31 | 0.29 | 0.31 | reused, 2026-11-29 |
| `dm-plain` | 0.73 | 0.75 | 0.73 | 0.75 | reused, 2026-11-29 |
| `main-server` | 0.71 | 0.82 | 0.51 | 0.53 | reused, 2026-11-29 |
| `voice-stage-4` | 0.87 | 1.02 | 0.66 | 0.73 | reused, 2026-11-29 |
| `voice-stage-live` | 6.21 | 14.67 | 6.00 | 14.40 | reused, 2026-12-04 |
| `voice-stage-streams` | 6.86 | 21.56 | 6.67 | 21.30 | reused, 2026-12-04 |
| `voice-focus` | 2.46 | 9.04 | 2.25 | 8.77 | reused, 2026-11-29 |
| `call-stage` | 0.88 | 1.21 | 0.72 | 1.00 | reused, 2026-11-29 |
| `settings-appearance` | 9.31 | 7.53 | 9.34 | 7.53 | reused, 2026-11-29 |
| `settings-account` | 0.16 | 0.16 | 0.16 | 0.16 | reused, 2026-11-29 |
| `settings-audio` | 2.48 | 2.54 | 2.48 | 2.51 | reused, 2026-12-04 |
| `server-settings-overview` | 0.76 | 0.80 | 0.73 | 0.75 | reused, 2026-11-29 |
| `server-settings-roles` | 0.69 | 0.71 | 0.66 | 0.66 | reused, 2026-11-29 |
| `search-results` | 1.82 | 1.87 | 1.50 | 1.46 | reused, 2026-11-29 |
| `profile-popup` | 0.88 | 1.37 | 0.88 | 1.37 | reused, 2026-11-29 |
| `image-viewer` | 0.08 | 0.08 | 0.08 | 0.08 | reused, 2026-11-29 |

Below 1 % what remains is glyph edges (two text rasterisers), line boxes rounded to whole pixels, the active
server tile's glow and 1–2 px placements, as in the earlier sets. Against 2026-12-04 every screen in voice or a call
moved 0.15 to 0.3 points away: the two-row user panel (T-9) against Electron's one row; that is all of the change in
`main-server`, `voice-stage-4` (now 1.02 in Matinee), `voice-*`, `call-stage` and, behind their dialogs,
`server-settings-*`. `settings-appearance` lost its badges (T-14) and stays where it was, its figure being
Electron's seven cards; `settings-audio` in Matinee is T-6's tracks. The screens that didn't change came out
byte-identical to the 2026-12-04 JPEGs. The pairs over 1 %, all differences of design recorded elsewhere:

- **The voice view** (`voice-stage-live`, `voice-stage-streams`, `voice-focus`, the owner's commit `d20ecf33`,
  `docs/FEATURES.md` "Voice view"): one grid of equal tiles, streams first, against Electron's large streams over
  a people strip with "+N more"; a focused stream fills the stage with no filmstrip. The dock has Spatial Audio
  (7.13) and, while focused, Stop watching. In Matinee the stream tiles are black against a light stage, which
  is most of its larger figure.
- **`settings-appearance`**: four theme cards against Electron's seven (Graphite, Graphite Light and the three
  Console themes were removed, CLAUDE.md), with no DARK / LIGHT / OLED badges (a22 T-14). Electron's Matinee page
  marks the Nocturne card; the native one marks Matinee's (T-5).
- **`settings-audio`**: Input and Output Volume, push-to-talk sounds and automatic sensitivity
  (`docs/FEATURES.md` "Settings → Audio", "Input modes").
- **`search-results`**: #general's three picture attachments have no files on either side; the native client
  draws empty frames, Chromium broken images with their alt text. Since 2026-12-04 the chat's lines also break
  between words (T-10) where Electron's page breaks "windo / ws" and "strea / m" mid-word, and the user panel is
  T-9's.
- **`profile-popup`**: the popout's quick-DM field is drawn focused (Electron's offscreen capture shows no focus);
  the channel behind shows "Loading history…" in Electron and is empty here (the native client fades that text
  in after 0.3 s, which a still never reaches).
- **`call-stage`** (1.21 in Matinee): perf2's unread tile stays in the native server bar (a DM is marked read
  only while the window has the focus, CLAUDE.md), the call panel reads "Call · perf2" where Electron prints
  the uid (quirk 71), and the user panel is T-9's.
- **`voice-stage-4`** (1.02 in Matinee): the user panel (T-9); the stage itself differs as before.

## The fixes, before and after

Each strip is the screen before the fix (left) and after it (right), one row per theme.

- [T-1](captures/fixes/T-1.jpg): the DM row's unread count on the avatar's top-right corner, not on its status dot.
- [T-2](captures/fixes/T-2.jpg): the user panel's "2 streams" on one line; the channel name now gives way.
- [T-3](captures/fixes/T-3.jpg): the spatial stage names bob by his nickname, Bobby, as the tiles do.
- [T-4](captures/fixes/T-4.jpg): `dm-plain` shows the Unencrypted chip and its notice (the capture's fixture).
- [T-5](captures/fixes/T-5.jpg): Settings → Appearance marks the captured theme's card (the capture tool).
- [T-9](captures/fixes/T-9.jpg): in voice the user panel gives your name and status their own line, the four
  buttons below (`main-server`, in voice in Squad; before: this set, 2026-12-04; after: the decision built,
  drawn by `decibell-capture` from `wip/fix-voice-ui` on 2026-12-06; the panel's lower 242 × 302 px).

## Regenerate

From `gpui-client/`:

```sh
# The capture binary (fat LTO isn't needed for pictures):
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
  tools/heavy.sh cargo build --locked --release -p decibell-app --features capture --bin decibell-capture
# The set: native in four themes, the pairs with the Electron captures kept in <work>/electron,
# index.html, table.md and docs/captures/*.jpg (under a minute):
tools/electron-captures/final-set.sh            # work dir: ~/.cache/decibell-dev/captures
# Or with the debug binary `cargo test --features capture` builds (it draws the same pictures: the 2026-12-06
# set was made with it, and the screens that hadn't changed came out byte-identical to the release build's):
DECIBELL_CAPTURE=$PWD/target/debug/decibell-capture tools/electron-captures/final-set.sh
# Electron pages (re)captured first, offscreen, connected only to a private compositor (not needed while
# Electron's fixtures don't change: Electron is abandoned and its captures are reused):
ELECTRON_PAGES=settings-audio,voice-stage-live ELECTRON_WAYLAND_DISPLAY=wl-decibell-test \
  tools/electron-captures/final-set.sh
# The check (the screens in each theme, T-1 to T-4, T-6, T-9 and the decisions' screens):
tools/heavy.sh cargo test --locked -p decibell-app --features capture --test theme_screens
```

The Electron side needs `electron-client/node_modules` (a link to the baseline checkout's) and the generated
`electron-client/src/components/emoji/twemoji-data.json` (copied from it); both are gitignored. It never uses an
installed app or a real profile. `final-set.mjs` alone redoes the pairs, the page, the table and the JPEGs from
existing captures; `final-set.mjs --list` names the screens.
