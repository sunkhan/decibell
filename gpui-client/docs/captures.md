# The capture set: four themes, Nocturne and Matinee beside Electron's

The native client's main screens in its four themes (Pure Black, the default; Pure Black (OLED); Nocturne;
Matinee), taken 2026-12-04 from `wip/fix2-captures` (the `gpui-client` head with the fixes of audit 2 and of
this set). Nocturne and Matinee stand beside the released Electron 0.9.4's own components drawn from the same
content; the Pure Black pair has no Electron counterpart and stands alone. What was wrong by eye is
[`audit2-themes.md`](audit2-themes.md) (T-1 to T-14; five fixed).

Each cell links one JPEG in [`captures/`](captures/): the native window's content area (1280 × 768, the title
bar left out) shown at 400 × 240, and in the paired themes the native beside Electron's at the same size when
Electron has the screen. 92 JPEGs at quality 72 (the old contact sheets' compression), 1.2 MB in all; the fixes'
before / after strips in [`captures/fixes/`](captures/fixes/) add 0.33 MB. The full-size pictures, the
difference images and a page of them (`index.html`) are written by `tools/electron-captures/final-set.sh` to
`~/.cache/decibell-dev/captures/final/`; they are not committed.

| Screen | What it shows | Pure Black | Pure Black (OLED) | Nocturne | Matinee |
|---|---|---|---|---|---|
| `auth` | the sign-in page, nothing typed | [native](captures/auth-pure-black.jpg) | [native](captures/auth-pure-black-oled.jpg) | [native · Electron](captures/auth-nocturne.jpg) | [native · Electron](captures/auth-matinee.jpg) |
| `auth-register` | the sign-up page | [native](captures/auth-register-pure-black.jpg) | [native](captures/auth-register-pure-black-oled.jpg) | [native · Electron](captures/auth-register-nocturne.jpg) | [native · Electron](captures/auth-register-matinee.jpg) |
| `main-home` | signed in as perf1: Home, the Friends page beside the DM list | [native](captures/main-home-pure-black.jpg) | [native](captures/main-home-pure-black-oled.jpg) | [native · Electron](captures/main-home-nocturne.jpg) | [native · Electron](captures/main-home-matinee.jpg) |
| `dm-plain` | a plaintext conversation with bob (no keys: the Unencrypted chip and notice) | [native](captures/dm-plain-pure-black.jpg) | [native](captures/dm-plain-pure-black-oled.jpg) | [native · Electron](captures/dm-plain-nocturne.jpg) | [native · Electron](captures/dm-plain-matinee.jpg) |
| `main-server` | Daily Gaming #general with the member list, in voice in Squad | [native](captures/main-server-pure-black.jpg) | [native](captures/main-server-pure-black-oled.jpg) | [native · Electron](captures/main-server-nocturne.jpg) | [native · Electron](captures/main-server-matinee.jpg) |
| `voice-stage-4` | four people in Lounge, alice speaking | [native](captures/voice-stage-4-pure-black.jpg) | [native](captures/voice-stage-4-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-4-nocturne.jpg) | [native · Electron](captures/voice-stage-4-matinee.jpg) |
| `voice-stage-live` | two live streams nobody watches (posters) and four people in the unified grid | [native](captures/voice-stage-live-pure-black.jpg) | [native](captures/voice-stage-live-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-live-nocturne.jpg) | [native · Electron](captures/voice-stage-live-matinee.jpg) |
| `voice-stage-streams` | two streams watched and nine people in the unified grid | [native](captures/voice-stage-streams-pure-black.jpg) | [native](captures/voice-stage-streams-pure-black-oled.jpg) | [native · Electron](captures/voice-stage-streams-nocturne.jpg) | [native · Electron](captures/voice-stage-streams-matinee.jpg) |
| `voice-focus` | carol's stream focused (no filmstrip since 2026-12-02) | [native](captures/voice-focus-pure-black.jpg) | [native](captures/voice-focus-pure-black-oled.jpg) | [native · Electron](captures/voice-focus-nocturne.jpg) | [native · Electron](captures/voice-focus-matinee.jpg) |
| `voice-spatial` | the 2D Spatial Audio stage over four people (native only) | [native](captures/voice-spatial-pure-black.jpg) | [native](captures/voice-spatial-pure-black-oled.jpg) | [native](captures/voice-spatial-nocturne.jpg) | [native](captures/voice-spatial-matinee.jpg) |
| `call-stage` | in a call with perf2: the stage over the DM | [native](captures/call-stage-pure-black.jpg) | [native](captures/call-stage-pure-black-oled.jpg) | [native · Electron](captures/call-stage-nocturne.jpg) | [native · Electron](captures/call-stage-matinee.jpg) |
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
| `toasts-main` | a toast of each severity over #general | [native](captures/toasts-main-pure-black.jpg) | [native](captures/toasts-main-pure-black-oled.jpg) | [native](captures/toasts-main-nocturne.jpg) | [native](captures/toasts-main-matinee.jpg) |
| `toasts-dialog` | a toast of each severity over the Go Live dialog | [native](captures/toasts-dialog-pure-black.jpg) | [native](captures/toasts-dialog-pure-black-oled.jpg) | [native](captures/toasts-dialog-nocturne.jpg) | [native](captures/toasts-dialog-matinee.jpg) |

## How the pictures are taken

- **Native**: `decibell-capture --app`, GPUI's headless test platform with the real renderer drawing into an
  offscreen texture and the bundled fonts only. No display server is involved: nothing appears on any screen
  and a sleeping display changes nothing. Every feature's panes are in the shell, as the app draws them.
- **Content**: the screens' fixtures (`crates/*/src/fixture.rs`), which mirror the local stack's seed
  (perf1 signed in, Daily Gaming, Lounge, bob / Bobby, …) without a server: the Electron pages replay the same
  fixtures, so a pair differs only where the clients do. Dates and counts are pinned to en-US on both sides,
  text is grayscale on both (`CAPTURE_GRAYSCALE_TEXT=1`).
- **Electron**: the renderer's real components (`tools/electron-captures/`, this tree's `electron-client/src`,
  which is 0.9.4's but for a few lines of the hotkey store and the keybinds tab that no screen here shows), with the baseline checkout's
  `node_modules` (`~/.cache/decibell-dev/electron-baseline`). Fifteen pages are the 2026-11-29 captures, reused
  (their fixtures have not changed in anything drawn); `settings-audio`, `voice-stage-live` and
  `voice-stage-streams` were captured on 2026-12-04, offscreen, with Electron connected only to a private
  compositor (`kwin_wayland --virtual`). Five screens have no Electron page: the native-only spatial stage, the
  Audio tab's lower half (native-only controls) and the two toast screens (the native toasts are the owner's).
- `tests/theme_screens.rs` (`decibell-app`, `--features capture`) draws every screen of the set in each theme:
  each theme reaches it (no two pictures alike, the theme's own title bar where no dialog dims the window),
  no surface colour of another theme where nothing dims the window, and what T-1 to T-4 fixed.

## Native against Electron (2026-12-04)

Percent of the 983,040 pixels of the content area that differ by more than 2 % in a channel
(`magick compare -metric AE -fuzz 2%`).

| screen | nocturne | matinee |
|---|--:|--:|
| `auth` | 0.19 | 0.19 |
| `auth-register` | 0.28 | 0.27 |
| `main-home` | 0.29 | 0.31 |
| `dm-plain` | 0.73 | 0.75 |
| `main-server` | 0.51 | 0.53 |
| `voice-stage-4` | 0.66 | 0.73 |
| `voice-stage-live` | 6.00 | 14.40 |
| `voice-stage-streams` | 6.67 | 21.30 |
| `voice-focus` | 2.25 | 8.77 |
| `call-stage` | 0.72 | 1.00 |
| `settings-appearance` | 9.34 | 7.53 |
| `settings-account` | 0.16 | 0.16 |
| `settings-audio` | 2.48 | 2.51 |
| `server-settings-overview` | 0.73 | 0.75 |
| `server-settings-roles` | 0.66 | 0.66 |
| `search-results` | 1.50 | 1.46 |
| `profile-popup` | 0.88 | 1.37 |
| `image-viewer` | 0.08 | 0.08 |

Below 1 % what remains is glyph edges (two text rasterisers), line boxes rounded to whole pixels, the active
server tile's glow and 1–2 px placements, as in the 2026-11-29 set. Against that set, `main-home` and `dm-plain`
came closer (T-1, T-4). The pairs over 1 %, all differences of design recorded elsewhere:

- **The voice view** (`voice-stage-live`, `voice-stage-streams`, `voice-focus`, the owner's commit `d20ecf33`,
  `docs/FEATURES.md` "Voice view"): one grid of equal tiles, streams first, against Electron's large streams over
  a people strip with "+N more"; a focused stream fills the stage with no filmstrip. The dock has Spatial Audio
  (7.13) and, while focused, Stop watching. In Matinee the stream tiles are black against a light stage, which
  is most of its larger figure.
- **`settings-appearance`**: four theme cards against Electron's seven (Graphite, Graphite Light and the three
  Console themes were removed, CLAUDE.md), with no DARK / LIGHT / OLED badges (a22 T-14).
- **`settings-audio`**: Input and Output Volume, push-to-talk sounds and automatic sensitivity
  (`docs/FEATURES.md` "Settings → Audio", "Input modes").
- **`search-results`**: #general's three picture attachments have no files on either side; the native client
  draws empty frames, Chromium broken images with their alt text.
- **`profile-popup`**: the popout's quick-DM field is drawn focused (Electron's offscreen capture shows no focus);
  the channel behind shows "Loading history…" in Electron and is empty here (the native client fades that text
  in after 0.3 s, which a still never reaches).
- **`call-stage`** (1.00 in Matinee): perf2's unread tile stays in the native server bar (a DM is marked read
  only while the window has the focus, CLAUDE.md), and the call panel reads "Call · perf2" where Electron prints
  the uid (quirk 71).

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
# Electron pages (re)captured first, offscreen, connected only to a private compositor:
ELECTRON_PAGES=settings-audio,voice-stage-live ELECTRON_WAYLAND_DISPLAY=wl-decibell-test \
  tools/electron-captures/final-set.sh
# The check (the screens in each theme, T-1 to T-4):
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
  tools/heavy.sh cargo test --locked --release -p decibell-app --features capture --test theme_screens
```

The Electron side needs `electron-client/node_modules` (a link to the baseline checkout's) and the generated
`electron-client/src/components/emoji/twemoji-data.json` (copied from it); both are gitignored. It never uses an
installed app or a real profile. `final-set.mjs` alone redoes the pairs, the page, the table and the JPEGs from
existing captures; `final-set.mjs --list` names the screens.
