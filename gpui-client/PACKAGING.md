# Packaging the native client

How the GPUI client becomes something that ships: the lean **ship build**, the **Linux packages**
(tarball, AppImage, `.deb`, the AUR recipe), the **Windows installer**, the **macOS (Apple Silicon)
bundle and `.dmg`** (§12), the **release workflow**, the **updater** and **crash reports**. Each mirrors
what the Electron client does (`electron-client/PACKAGING.md`, `electron/main/{update,sentry}.ts`) unless
a section says otherwise. Measurements are in §9; what only the owner can decide or do is in §11.

## 1. Build flavours

| Flavour | Command (from `gpui-client/`) | What is in it |
|---|---|---|
| **development** (default) | `cargo build --release -p decibell-app` | every screen (`--screen`), self-test (`--selftest`), fixture, the scroll benchmark, the release crate's test hooks (`DECIBELL_TEST_*`) |
| development + local stack | `… --features dev-local` | the above, plus `DECIBELL_CENTRAL`, `--login`, the stdout markers and the control pipe (never shipped) |
| capture tool | `cargo run -p decibell-app --features capture --bin decibell-capture` | the above, plus GPUI's test platform |
| **ship** | `cargo build --release -p decibell-app --no-default-features --features ship` | none of that: the app, the updater, crash reports |

`decibell-app/src/lib.rs` refuses a mix at compile time (`ship` with `dev`, `dev-local` or `capture`; `ship`
in a debug build; `ship` when the model's `local-central` is on — `decibell_model::core::DEVELOPMENT_BUILD`).
`decibell-harness`'s `ship` feature compiles the self-tests' probes out (their `DECIBELL_TEST_PROBES`
switch is gone from the binary). The ship build:

- never honours `DECIBELL_CENTRAL`: the core's `local-central` is off (the assertion above), and
  `packaging/check-ship.sh` refuses a binary in which the string occurs at all, with the other
  development strings (`DECIBELL_TEST_`, `DECIBELL_DEV_*`, the stack's password, self-test names);
- keeps the at-rest key in the OS keychain (`decibell_app::app::local_key_provider`: `FileKey` only in
  development or debug builds);
- reads the baked resources beside the executable (`resources/install.json`, `sentry.json`,
  `gifs.json`: §2; inside `Contents/Resources/` in a macOS `.app` bundle: §12), as Electron reads
  `process.resourcesPath`;
- takes `--theme`, `--perf`, `--hotkey=`, `decibell://` links, `--version`, `-h` (and the updater's
  hidden `--update-trial=`, `--apply-update`, the installer's `--create-shortcut`); anything else is an
  unknown argument.

Releases build it with `CARGO_PROFILE_RELEASE_STRIP=false`: the packaging step splits the symbols off
into `decibell-<v>-linux-x86_64.debug` on Linux or `decibell-<v>-macos-arm64.dSYM.zip` on macOS (kept as
workflow / release assets for symbolicating crash reports) and strips the shipped binary.

**The one version** is `electron-client/package.json`'s (`decibell-release`'s `build.rs` reads it into
`decibell_release::VERSION`; also `DEP_DECIBELL_RELEASE_VERSION` for the app's Windows resources). About,
the device list (`CoreOptions::app_version`), the updater, crash reports, `--version`, the Windows
version resource, the packages and their file names all use it. A native release is tagged
`native-v<that version>` (§5).

## 2. What a package contains (Linux)

Every package holds the same program directory: `decibell` (stripped), `resources/install.json`
(`{"kind": …, "version": …}`: the updater's mode and the crash reports' `install_kind` come from it),
`resources/sentry.json` / `gifs.json` when the release baked them, `licenses/THIRD_PARTY_LICENSES.md`,
plus the desktop entry `decibell.desktop` (`MimeType=x-scheme-handler/decibell;`, `Exec=decibell %U`,
`StartupWMClass=decibell`) and the icon in the hicolor sizes 16–512 (`assets/linux/icons`, cut from
`electron-client/resources/icon.png` by `packaging/gen-icons.py`). All assets (fonts, icons, the Twemoji
pack, the emoji data, KaTeX fonts, sounds) are **inside the executable** (§9.3). The program finds
`resources/` beside its own executable (symlinks resolved), registers nothing (no URL handler, no
autostart: the package's desktop entry does that), writes only to its profile, and runs from a
read-only directory (checked: §10).

| Package | Built by | Layout | Updates |
|---|---|---|---|
| `decibell-<v>-linux-x86_64.tar.xz` | `packaging/linux/package.sh` | `decibell-<v>-linux-x86_64/{decibell, resources/, share/applications, share/icons, licenses/, README.txt}` | notify-only |
| `Decibell-<v>-x86_64.AppImage` | the same, with `appimagetool` and the type-2 runtime | AppDir: the program directory, `AppRun → decibell`, `decibell.desktop`, `decibell.png`, `.DirIcon`, `usr/share/{applications,icons}` | **self-update** (as Electron's AppImage) |
| `decibell-native_<v>_amd64.deb` | `packaging/linux/mkdeb.py` (no dpkg needed; `dpkg-deb --info` checks it in CI) | `/usr/lib/decibell/{decibell,resources}`, `/usr/bin/decibell →`, `/usr/share/{applications,icons/hicolor,doc/decibell-native}` | notify-only |
| AUR `decibell-native-bin` | `aur/decibell-native-bin/PKGBUILD` (consumes the tarball) | as the `.deb`, licences in `/usr/share/licenses/decibell-native-bin/`; `install.json` says `aur` | notify-only |

Electron ships AppImage, `.deb` and `.pacman` on Linux. Not built here: **`.pacman`** — Electron's is
electron-builder's fpm output, which its AUR package unpacks; this client's AUR recipe consumes the
tarball directly (makepkg builds the pacman package on the user's machine with correct metadata), and a
hand-assembled `.pkg.tar.zst` without makepkg would be a second, unchecked package format.

`.deb` dependencies (`mkdeb.py`): exactly the shared libraries `decibell` links (`check-ship.sh` keeps the
allow-list: libc, libgcc_s, libxkbcommon(-x11), libxcb(-xkb), libva(-drm), libdrm, libopus, libpipewire-0.3,
libasound) by Ubuntu 24.04 / Debian 13 names (with the pre-t64 names as alternatives), plus the Vulkan
loader. The binary is built on Ubuntu 24.04 and needs glibc ≥ 2.39 (as Electron's addon does) and
DT_RELR support (glibc ≥ 2.36; `build.rs` links with `-z pack-relative-relocs`, §9.2). The `.deb`
conflicts with `decibell-electron-client` (both install `/usr/bin/decibell` and handle `decibell://`).

## 3. Windows

**The installer** is NSIS, as Electron's (electron-builder generates its script and cannot package a native
executable, so `packaging/windows/decibell.nsi` is written by hand with the same behaviour): per user, no
administrator rights, `%LOCALAPPDATA%\Programs\Decibell Native` (Electron's one-click installer uses
`Programs\decibell-electron-client`, its package name, and the shortcut "Decibell"), a Start menu shortcut, an "Apps & features" entry
(`HKCU\…\Uninstall\DecibellNative`), and the `decibell://` keys HANDOFF.md §6 lists, under
`HKCU\Software\Classes\decibell`: `(Default)` = `URL:Decibell`, `URL Protocol` = `""`,
`DefaultIcon\(Default)` = `"<dir>\decibell.exe",0`, `shell\open\command\(Default)` =
`"<dir>\decibell.exe" "%1"`. The app never writes the registry. The uninstaller removes exactly what was
installed (the protocol key only while it still points here) and leaves the profile, as Electron's does.
Electron ships no portable zip; neither does this.

`packaging/windows/package.ps1` stages `decibell.exe`, writes `resources/install.json` (`nsis`), **finds
the DLLs by walking the PE import tables**
(`packaging/windows/dlls.py`, normal and delay-load imports, recursively) through vcpkg's
`installed\x64-windows\bin` — so the list is whatever the overlay's install tree really holds
(the green dry run's: FFmpeg's `avcodec`, `avdevice`, `avfilter`, `avformat`, `avutil`, `swresample`,
`swscale`, then `dav1d.dll`, `SvtAv1Enc.dll` and its `fastfeat.dll`; §9.5 says which import pulls each in)
— and copies the Visual C++ runtime (`vcruntime140*.dll`, `msvcp140.dll`) app-local from Visual Studio's
redistributable folder. A DLL found nowhere fails the build. Each DLL is printed with its size and the
modules that import it (`dlls: ship avfilter-11.dll  3,858,432 bytes  <- avdevice-62.dll`; "(delay)" marks
a delay-load import), and the same lines are the workflow's `dlls.txt` artifact; the package step then
lists the staged files with their sizes. Then it runs `check-ship.sh`
with Git for Windows' `bash.exe` by its path (a bare `bash` on a hosted runner can be WSL's launcher):
on a PE file it checks the development strings, `--version` (which loads every imported DLL, so it runs
once they are beside the executable) and the GUI subsystem (no console window); the ELF checks (build id,
RPATH, the allowed shared libraries) have no PE twin there, and the DLL walk is what checks the imports.

`packaging/windows/test-install.ps1` (run by the workflow on the runner) installs silently into a
temporary folder, checks the files, every registry value above, the shortcut's AppUserModelID, runs
`decibell.exe --version` from the install (every imported DLL must load), uninstalls silently and checks
nothing is left.

**The executable's identity** (`crates/decibell-app/build.rs` + `build/winres.rs`): a Win32 `.res`
written by the build script itself — no resource compiler, nothing to install on the runner; link.exe /
lld-link take a `.res` as input (checked on Linux with `llvm-cvtres` + `llvm-readobj --coff-resources`,
and against `llvm-rc`'s output for the version block) — holding the app icon
(`electron-client/resources/icon.ico`, resource 1, which GPUI's `load_icon` loads for the window), the
version information (the one version). The **application manifest** is GPUI's own, not ours:
`gpui_platform` switches gpui's `windows-manifest` feature on for Windows whatever the workspace's features
say, so every build already embeds `gpui.manifest.xml` as resource 1 (PerMonitorV2 DPI awareness, Common
Controls 6, the segment heap), and a second manifest in our `.res` failed the link on the runner (CVT1100
"duplicate resource. type:MANIFEST, name:1", 2026-11-27: the first Windows link of this build script). What
GPUI's lacks against the one first written here: `longPathAware` (paths over 260 characters; adding it is a
GPUI patch to that file, not done) and an `assemblyIdentity`. The
ship build opens no console (`windows_subsystem = "windows"`; development builds keep stderr). At start
the process sets the AppUserModelID `com.decibell.native` (`decibell_release::APP_USER_MODEL_ID`), and
the Start menu shortcut carries the same id: NSIS cannot set that property, so the installer runs
`decibell.exe --create-shortcut <lnk>` (IShellLink + IPropertyStore, `decibell_release::win`), falling
back to a plain shortcut.

On X11 the window gets `_NET_WM_ICON` (GPUI's `WindowOptions::icon`, its only icon option and X11-only)
from the 64 px icon; Wayland and desktops on X11 take the icon from the desktop entry.

## 4. Licences

`packaging/licenses.py` writes `THIRD_PARTY_LICENSES.md` for the flavour and target being packaged:
every Rust crate linked (from `cargo metadata`, normal dependencies only) with its own licence files
(deduplicated: ~660 crates, ~1.1 MB of text on Linux), the C libraries (Linux: FFmpeg, dav1d, SVT-AV1 with
its AOM patent licence, the NVIDIA and Vulkan headers compiled into FFmpeg, from the prefix's
`share/licenses` and headers; macOS: FFmpeg with VideoToolbox, dav1d, SVT-AV1 from `vendor/ffmpeg/share/licenses`
with Apple system frameworks listed under "Not shipped"; Windows: every vcpkg port's `copyright`), the
bundled assets (the fonts' OFL texts, Twemoji's CC-BY 4.0 attribution, emoji-mart's MIT, KaTeX, Lucide,
highlight.js). It fails on a crate with no licence or a copyleft-only one (`self_cell` is
`Apache-2.0 OR GPL-2.0`: used under Apache).

**FFmpeg is LGPL-2.1-or-later and statically linked on Linux and macOS.** LGPL-2.1 §6 asks, for a work
linked with the Library: (1) prominent notice that the Library is used and is LGPL, with a copy of the
licence; (2) the Library's copyright notice among any the program displays (it displays none); (3) a way
for the user to modify the Library and relink — (a) the Library's source and the work in relinkable form,
(b) a shared library, (c) a written offer for three years, or (d) equivalent access from the same place as
the binary; (4) no terms forbidding modification for own use or reverse engineering to debug it; (5) no
further restrictions. How the packages answer: (1) the generated file's FFmpeg section, installed with
every package (`licenses/THIRD_PARTY_LICENSES.md` on Linux/Windows, `Contents/Resources/THIRD_PARTY_LICENSES.md`
on macOS); (3) Linux and macOS use **(d)**: every release carries the exact `ffmpeg-<v>.tar.xz`,
`dav1d-<v>.tar.bz2` and `SVT-AV1-<v>.tar.gz` the binary was built from (SHA-256-pinned by
`tools/build-ffmpeg.sh`, attached by the workflow) and the script with the configure line, and the client's
own source at the tag is in the same public repository: rebuild FFmpeg from a modified tree into
`vendor/ffmpeg`, then the ship build (§1). Windows uses **(b)**: the FFmpeg DLLs sit beside `decibell.exe`
and can be replaced. (4)–(5) are the project licence's to honour — the repository has no `LICENSE` file
(§11). SVT-AV1 (BSD-3-Clause-Clear + AOM Patent License 1.0) and dav1d (BSD-2-Clause) need their notices
reproduced: they are in the file.

## 5. The release workflow

`.github/workflows/gpui-release.yml` ("Native Client Release"):

- **`native-v<VER>` tag** (proposed pattern; `ev*` is Electron's, `v*` the dead Tauri one). Rule: `VER`
  must equal `electron-client/package.json`'s version at the tagged commit (the `version` job fails
  otherwise). Both clients share the version number; Electron `ev0.9.5` and native `native-v0.9.5` may be
  different commits.
- **push to `main`** touching the packaging (`paths:` the workflow, `gpui-client/VERSION`,
  `gpui-client/packaging/**`, the release and installer crates, the app's manifest / build script /
  Windows resources, `assets/app/**`, `assets/linux/**`, `aur/decibell-native-bin/**`), or a manual run:
  the **dry run** — the same build and packaging, artifacts only. No release, no tag, no channel update,
  no secrets baked (the `publish` job's `if:` requires a tag push; the bake steps require `PUBLISH`).

Jobs: `version`; `linux` (Ubuntu 24.04: GPUI fetch + patches, the client's FFmpeg from
`tools/build-ffmpeg.sh` (cached with its sources), the assets (`tools/fetch-assets.mjs`), `cargo test -p
decibell-release`, the ship build, `package.sh` with appimagetool + the type-2 runtime, checks: the
tarball's and the `.deb`'s files, the kind and version in each package's `resources/install.json` (the
AppImage's from `--appimage-extract`), `desktop-file-validate`, the AppImage's `--version`, `install-size.sh`);
`windows` (the same vcpkg pin, overlay and binary cache key as the Windows Native Check's gpui-client job,
the ship build, `package.ps1`, `test-install.ps1`, `tools/perf/windows/install-size.ps1` on the staged
tree); `macos` (`macos-latest`, Apple Silicon `aarch64-apple-darwin`, `MACOSX_DEPLOYMENT_TARGET=12.3`,
`RUSTFLAGS="-C target-cpu=apple-m1"`, GPUI fetch + patches, static LGPL FFmpeg from
`tools/build-ffmpeg.sh`, `tools/fetch-assets.mjs`, `cargo test -p decibell-release`, ship build, optional
Developer ID certificate import, `packaging/macos/package.sh` producing `.zip`, `.dmg`, and `.dSYM.zip`,
and smoke checks unpacking the zip, verifying `Info.plist`, `install.json`, `Decibell.icns`,
`THIRD_PARTY_LICENSES.md`, `--version`, `codesign --verify`, and mounting/verifying the `.dmg`: §12);
`publish` (tags only): the feed (`packaging/feed.py`), signed when the `UPDATE_SIGNING_KEY` secret
exists (and refused when `UPDATE_PUBLIC_KEY` is set without it), `gh release create native-v<VER>
--latest=false`, the channel update, and the guard below. Artifacts: `gpui-linux` (tarball, AppImage,
`.deb`, `.debug`, the C sources, `build-ffmpeg.sh`), `gpui-windows` (installer, `dlls.txt`), `gpui-macos`
(`.dmg`, `.zip`, `.dSYM.zip`).

### Releases while both clients ship

The Electron client's updater (electron-updater 6.8.3, `provider: github`, `allowPrerelease` unset) asks
`https://github.com/sunkhan/decibell/releases/latest` for the release GitHub flags as **latest** and then
downloads `latest.yml` / `latest-linux.yml` / `latest-mac.yml` from it. **A native release that became
"latest" would break auto-update for every Electron install** (`ERR_UPDATER_CHANNEL_FILE_NOT_FOUND`,
"Cannot find latest.yml in the latest release artifacts") until the next Electron release. So:

- native releases are created with `--latest=false` (never the default) and are **not** pre-releases (they
  are real releases of this client; a pre-release flag would also hide them from people browsing);
- the channel release `native-latest` is a **pre-release** (it can never be "latest") holding only the feed;
- after publishing, the workflow reads `releases/latest` back and **fails loudly** unless it names an `ev*`
  tag, printing the repair: `gh release edit <the newest ev* tag> --latest --repo sunkhan/decibell`; a read
  that fails five times fails the run too (with the command to check by hand), so an unchecked release never
  looks checked;
- the native updater **never asks for `releases/latest`** and ignores Electron's tags and assets (§6).

### Release candidates (test builds for the owner and friends)

Owner request, 2026-11-29: installers people can download before the first real native release. A candidate
is a **GitHub pre-release** made from a dry run's artifacts, never a `native-v*` tag (that would publish):

```sh
gh workflow run "Native Client Release" --ref gpui-client          # the dry run: builds and checks, publishes nothing
gh run download <run id> -n gpui-linux -D rc/linux && gh run download <run id> -n gpui-windows -D rc/windows
gh release create native-<VER>-rc<N> --repo sunkhan/decibell --target <the run's commit> \
   --prerelease --latest=false --title "…" --notes-file notes.md rc/windows/* rc/linux/*
gh api repos/sunkhan/decibell/releases/latest --jq .tag_name       # must still print an ev* tag
```

- The tag `native-<VER>-rc<N>` starts no workflow (`native-v*`, `ev*` and `v*` are the only tag triggers) and
  a pre-release can never be "latest", so Electron's updater is untouched; check `releases/latest` anyway.
- A dry run bakes nothing: no `sentry.json` (no crash reports), no `gifs.json` (no GIF search), no update key.
  The candidate checks the `native-latest` feed like any ship build; until a real release exists that is a
  404, shown as up to date. **A candidate carries the plain version** (`0.9.4`), so the real release of the
  same version is not offered to it ("versions only go up"): testers install it by hand, or the first real
  release takes the next version.
- It runs against the **live** servers with real accounts, as a new device with its own profile
  (`~/.config/decibell`, `%APPDATA%\decibell`), beside the Electron client. On Windows the installer takes
  the `decibell://` keys; the `.deb` conflicts with Electron's.
- Before publishing, on Linux: `packaging/check-ship.sh` on the tarball's binary, `--version` of it and of
  the AppImage, and a start without network or the desktop's keyring:
  `unshare -rn dbus-run-session -- env DECIBELL_USER_DATA_DIR=<scratch> <binary> --perf` (a `first-frame`
  line; the private bus has no secret service, so nothing reaches the keyring). The Windows installer is
  only what CI checked (install, `--version`, uninstall on a runner without a GPU).
- To withdraw one: `gh release delete native-<VER>-rc<N> --cleanup-tag --repo sunkhan/decibell`.
- **A pacman package of a candidate, beside the Electron one: `aur/decibell-gpui/`** (owner request and name,
  2026-11-29). It unpacks the candidate's tarball (hash pinned) under names of its own: the command
  `decibell-gpui`, `/usr/lib/decibell-gpui/`, `decibell-gpui.desktop` ("Decibell (GPUI)"), the icon
  `decibell-gpui`; `install.json` says `aur` (notify-only updates). No file of it is in `decibell-bin`, which
  owns `decibell.desktop` and the icon `decibell` (checked against the installed package), so both stay
  installed; `aur/decibell-native-bin` is the switch-over package that replaces `decibell-bin` instead.
  `pkgver` is `<VER>rc<N>`, which pacman sorts before `<VER>`. Build and install:
  `cd aur/decibell-gpui && makepkg -si`. For the next candidate: `_rc`, the hash
  (`sha256sum` of the tarball), `makepkg --printsrcinfo > .SRCINFO`. With both installed, the window's
  `app_id` is still `decibell`, so the task manager groups it with the Electron entry (same icon), and the
  desktop entry lists `x-scheme-handler/decibell` without becoming the default where one is set.
  **Not on the AUR**: publishing there is the owner's call (the AUR wants `-bin` in the name of a package
  of prebuilt files, and a package can only be deleted there by request).

**`native-0.9.4-rc1`** (2026-11-29): from run 46261302011 on `05c5effc`; Windows installer, AppImage,
tarball, `.deb`, the symbols and the FFmpeg / dav1d / SVT-AV1 sources. On this machine the tarball's binary
passed `check-ship.sh` and drew its first frame in 178 ms (Vulkan, Vulkan Video probed) in an empty network
namespace. Nobody has run the Windows build on real graphics hardware yet: the owner and friends are the
first (`docs/windows-owner-checks.md`).

**`native-0.9.4-rc2`** (2026-11-30): from run 46413226674 on `9bb797c2`; adds the Pure Black and Pure Black
(OLED) native themes (Pure Black default, bundled IBM Plex Sans), uncapped low-power stream pacing and GPUI
`FramePacer` timer backoff (`0052`), native GPUI `.hover()` / `.group_hover()` styles across controls and
settings, plus the post-RC1 Linux ALSA `pulse:DEVICE` audio routing, 4K120 hardware encode ceiling, and
correctness / leak fixes. The tarball's binary passed `check-ship.sh` (`0.9.4`).

**`native-0.9.4-rc3`** (2026-11-30): from run 46509536538 on `e2fd1b3a`; cuts idle, attachment-channel
scrolling, voice-join, and screen-share streaming RAM across `gpui-client` and `decibell-core` (glibc
`mallopt` `M_MMAP_THRESHOLD=128 KiB` / `M_ARENA_MAX=4`, GPUI patch `0053`, bounded `24 MiB` sprite cache and
two-tier `Pictures` budgets, cached voice-join encoder probe, zero-copy borrowed `AVFrame` BGRA pass-through
into NVENC, 2-slot capture pools, clamped PipeWire SHM slots, and tuned NVENC surface counts). The tarball's
binary and AppImage passed `check-ship.sh` and `--version` (`0.9.4`).

**`native-0.9.4-rc4`** (2026-12-01): from run 46542473641 on `a1ee793e`; adds zero-allocation send-side XOR
FEC (`FEC_GROUP_SIZE = 5`) on outgoing multi-packet video frames, bounded high-fps sub-frame burst pacing
(Windows `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + wall-clock deadline), resilient `VideoReceiver` PLI
recovery across lost PLIs / incomplete recovery IDRs with superseded-assembly pruning (`DELIVERY_HOLD = 25 ms`,
`280 ms` PLI retry), and direct lock-free `force_keyframe` signalling from `decibell-video-recv`. The tarball's
binary and AppImage passed `check-ship.sh` and `--version` (`0.9.4`).

**`native-0.9.4-rc5`** (2026-12-02): from run 46927568735 on `d20ecf33`; adds voice E2EE hardening (2,048-entry
wrap-aware sliding anti-replay filter in `frame_crypto.rs`, staggered periodic MLS `self_update` forward-secrecy
rotation, and 20-digit spoken Voice Privacy Code from `epoch_authenticator` on `#voice-e2ee`), DeepFilterNet3
neural noise suppression, cascaded dual-output AEC3 loopback, stereo 48 kHz Music / Studio Mode, interactive 2D
binaural Spatial Audio stage, `"You're muted"` / PTT cues / clipping indicators, unified 16:9 voice grid,
Discord-style toasts, and `Console` / `ConsoleSplit` theme cleanup. The tarball's binary and AppImage passed
`check-ship.sh` and `--version` (`0.9.4`).

**`native-0.9.4-rc6`** (2026-12-06): from run 47662695377 on `f2686400`; the owner's decisions of 2026-12-05
with their review's fixes (`docs/decisions-2026-12-05/REVIEW.md`) and audit 2's fixes: Opus DTX off in normal
voice, Linux audio streams at 48 kHz, the setting "Ignore spatial position for Studio Mode", the Go Live bitrate
as the total sent with loss-recovery parity inside it, senders serving viewers' NACKs, the voice grid's reserved
people tile and "+N streams" tile, the two-row user panel in voice, toasts over the middle view and the
"New sign-in" banner, message text breaking between words, the "too large to show" picture rule, the 6-hourly
update check, and central's `MEMBERSHIP_REMOVED` push (it needs central rebuilt from this branch: the change is
not on `main`). The tarball's binary passed `check-ship.sh` and `--version` (`0.9.4`), the AppImage `--version`,
and the binary drew its first frame in 167 ms in an empty network namespace on a private profile. Testers
should all take rc6: a viewer on rc6 watching a streamer on rc5 waits longer for a keyframe after a loss.

**`native-0.9.4-rc7`** (2026-12-08): from run 48168908399 on `220d11ac`; adds Secondary Audio Input in
`decibell-core` and Settings → Audio (dual-device capture, 48 kHz resampling, drift-bounded mixing,
independent activity gating, 0–200% volume, optional HPF/NS/AGC, Studio Mode stereo support, and mic test /
loopback integration), the redesigned 3-row user panel island aligned with the message composer with the new
Mic & Noise popover and in-voice "Hear myself" loopback, both mute and deafen icons shown for deafened
users, the redesigned Go Live dialog with `1440p` and sideways-expanding Advanced settings, Pure Black &
OLED theme polish with bundled IBM Plex Sans and floating message hover actions, role-only username colors
(white in chat, slate-gray in member lists), larger search result image/video thumbnails and inline playable
audio cards, and viewport-clipped image viewer enter/exit flight animations. The tarball's binary passed
`check-ship.sh` (`0.9.4`), both the tarball binary and AppImage reported `decibell 0.9.4`, and the binary
drew its first frame in 212.3 ms in an empty network namespace on a private profile.

**`native-0.9.4-rc8`** (2026-12-09): from run 48362991759 on `871e2765`; fixes remote stream stutters and
freezes in `decibell-core`'s NACK/PLI recovery path: prunes superseded incomplete keyframes behind the
delivery cursor (stopping zombie NACKs and delayed 500 ms PLI loops), suppresses duplicate delta-driven
PLIs while a recovery IDR is actively assembling or repairing (`pli_interval_warm` `280 ms` → `600 ms`),
adds a `6 ms` reorder grace against spurious NACKs on minor UDP/FEC reordering, aligns viewer NACK batching
with the sender's per-NACK resend cap (`16`) without burning retries on unrequested indices, fails fast at
`DELIVERY_HOLD` (`25 ms`) on shattered deltas (>16 lost packets), tightens receive maintenance (`10 ms`),
`NACK_RETRY` (`50 ms`), and `NACK_HOLD` (`100 ms`), releases `VideoSender`'s history lock before
`socket.send()`, paces multi-packet resends in 4-datagram mini-bursts (`500 µs` gap), and caps the 10%
resend bucket burst at `250 ms`. CI checked the Linux packages (`check-ship.sh`, `--version`) and Windows
installer (install, `--version`, uninstall).

**`native-0.9.4-rc9`** (2026-12-13): from run 49047915652 on `bcb851d6`; adds Remote Game Takeover
(Phase 1 & 2: E2EE UDP `REMOTE_INPUT_SEALED` in community voice channels and `MediaSocket::Sealed` in DM
calls, host consent banner, "Stop remote control" global panic hotkey, Windows `SendInput` + WGC window
focus guard + ViGEmBus multi-slot virtual Xbox 360 gamepads `P1`–`P4`, Linux Wayland-only
`org.freedesktop.portal.RemoteDesktop` + `/dev/uinput` hosting with X11 viewer support and inline notice,
and `0055-gpui-pointer-lock.patch` for `Ctrl+Alt+L` 3D relative mouse lock), plus Threads & Forums,
Activity Presence, redesigned profile popups / DM sidebar, and Deep Ink anchored tooltips. CI checked
the Linux packages (`check-ship.sh`, `--version`) and Windows installer (install, `--version`,
uninstall).

**`native-0.9.4-rc10`** (2026-12-13): from run 49109416544 on `fa69dc64`; fixes the stuck *"Reconnecting…"*
spinner over smooth streams (clears `StreamStates.stalled` on `StreamEvent::Picture`, calls
`StreamStates::forget` on stream end, emits `Resumed` on viewer reset, and gates stream overlays on live
`viewer.stream().is_stalled()`), fixes Windows `host_mouse_yield` false-positive 500 ms pointer freezes
(25 ms async `SendInput` settle guard, 24 px drift check against both pre-inject and target cursor, disabled
in 3D relative mode, throttled UIPI `SendInput == 0` warning), auto-focuses the stream surface on KB+Mouse
grant, forwards `ModifiersChangedEvent` (`Shift`/`Ctrl`/`Alt`/`Meta`) and X1/X2 mouse buttons, auto-pauses
engagement on window blur, and eliminates stuck LMB releases via a capture-phase window `MouseUpEvent`
guard, `MouseMoveEvent::pressed_button` reconciliation, redundant absolute-move suppression, and per-key
tap tracking. CI checked the Linux packages (`check-ship.sh`, `--version`) and Windows installer (install,
`--version`, uninstall).

## 6. Updates

`decibell-release` (`update.rs`, `feed.rs`, `apply.rs`, `http.rs`) + `decibell-app/src/updater.rs`:
`update.ts` state for state and string for string, through the model's `UpdateStore` (Settings → About,
the user panel's chip).

**Modes** (`detectMode`): **disabled** in a development build or a ship binary outside a package
(Electron: `!app.isPackaged`; About: "Updates are disabled in development builds."); **self-update** for
the Windows installer's install, a Linux AppImage (`APPIMAGE` set by the AppImage runtime, its folder
writable), and a macOS `.app` bundle (`macos-app` in `Contents/Resources/install.json`, when its parent
directory is writable and the app is not App Translocated: §12); **notify-only** for every other package
— the tarball, the `.deb`, the AUR package, or a read-only / translocated macOS `.app` — exactly as
Electron's `.deb` / `.pacman` / AUR installs: "<v> is available." and "Open release page". (Electron's AUR
build reports notify-only, not disabled: `update.ts` returns `notify-only` for any packaged Linux install
without `APPIMAGE`.)

**Where the feed is**: one fixed URL that only native releases write, so no GitHub API, no rate limit, and
nothing an Electron release does can change it: `https://github.com/<repo>/releases/download/native-latest/decibell-native.json`
(+ `.sig`). `<repo>` and the channel tag are baked (`DECIBELL_UPDATE_REPO`, default `sunkhan/decibell`;
`DECIBELL_UPDATE_CHANNEL`, default `native-latest`). Until the first native release the URL answers 404,
which reads as "You're up to date", not an error. Alternatives considered: `releases/latest` (Electron's —
impossible while both ship); the releases API filtered by tag (60 requests / hour per address
unauthenticated, shared behind NAT); the Atom feed filtered by tag (only the newest ten releases: ten
Electron releases in a row would hide the native one).

**Trust**: the feed and the downloads come over HTTPS (rustls, Mozilla's roots) from `github.com` and the
two hosts its downloads redirect to (`objects.githubusercontent.com`, `release-assets.githubusercontent.com`);
the client contacts no other host, follows redirects only among them, and the feed's download URLs must be
on `github.com/<repo>/releases/download/`. electron-updater trusts exactly HTTPS + the SHA-512 in its
`latest*.yml`. This client adds: **with a public key baked in** (`DECIBELL_UPDATE_PUBLIC_KEY` at build time,
the `UPDATE_PUBLIC_KEY` repository variable), the feed's Ed25519 signature must verify or nothing is
offered; the download must match the feed's size and **SHA-512** before it is staged, and again before it
is applied; versions only go up; a version that failed to start is never offered again. Without a key, the
check is HTTPS + SHA-512 (Electron's level).

### Signing key (the owner's commands)

Make the key once, offline (never in the repository, never on CI unless you choose so):

```sh
openssl genpkey -algorithm ed25519 -out decibell-update.pem
openssl pkey -in decibell-update.pem -pubout -outform DER | tail -c 32 | base64   # → UPDATE_PUBLIC_KEY
```

Put the second line's output in the repository **variable** `UPDATE_PUBLIC_KEY` (it is public); from the
next release on the binaries refuse unsigned feeds. Either store the PEM as the **secret**
`UPDATE_SIGNING_KEY` (the publish job signs), or sign by hand before the channel is updated:

```sh
openssl pkeyutl -sign -inkey decibell-update.pem -rawin -in decibell-native.json | base64 -w0 > decibell-native.json.sig
```

(`packaging/tests/release_e2e.py` uses these exact commands against a test key.)

**When**: 5 s after the main window's first frame (`kickoffInitialCheck`), on Check now / Try again, and every
6 hours while running (`RECHECK_EVERY = Some(6 h)`, owner decision a24 (9), 2026-12-05): after each check ends, its
result whatever it is, the next is 6 hours later. One GPUI `Task` timer is stored (re-arming replaces and cancels the
pending one). On system wake (`App::on_system_wake`: logind's `PrepareForSleep` on Linux, `PBT_APMRESUMEAUTOMATIC`
on Windows, both registered by GPUI for every app) the timer is armed from the wall clock against the last check's
end: `WAKE_CHECK_DELAY` (30 s) when 6 hours have passed or no check has run yet, else what is left of the 6 hours,
but never less than 30 s, and never later than a retry already armed; a clock that went back counts as "just
checked". After a wake the network may not be back: a check that fails and that the wake interrupted, or that began
within `WAKE_RETRY_WINDOW` (2 minutes) after it, is tried once more 30 s later; if that fails too, the next check is
6 hours away (one retry per wake: the first check the wake concerns spends it, failed or not; a clock set back or
forward between the wake and the check puts the check outside the window). A timer that fires more than
`LATE_TIMER` (10 s) past its deadline by the wall clock (the machine slept through it: Linux's timer doesn't count
the time asleep, Windows' thread-pool timer may fire at the resume, before the wake notice) counts as a wake and
waits 30 s instead of checking at once. While a downloaded update waits for Restart the timer
fetches nothing and goes again in 6 hours. An automatic check doesn't put "Checking…" over a result About shows, and
its error doesn't hide an update already found (it is logged). The rules are `decibell_release::update::Schedule`'s.
A check while one runs is ignored; a disabled build never checks. The check runs on a thread (`decibell-update`)
that exists only while it runs.

**Download**: to `<profile>/update/<file>.partial`, resumed with `Range: bytes=<n>-` (a `206` whose
`Content-Range` starts there; anything else restarts) up to three times in one check, and at the next
check after that; a partial download of another release is discarded. Verified (size, SHA-512), renamed,
recorded in `staged.json`. A later check finds it staged and downloads nothing (electron-updater's cache).

**Apply, with a trial start and rollback** (`apply.rs`). The **old** version — known to work — applies a
staged update at its next start, before any window (electron-updater installs at quit:
`autoInstallOnAppQuit`), or at once with Restart (About's button, the chip), which starts the old version
again with `--apply-update` and quits. It gives up the profile, puts the new version in place keeping the
old (AppImage: `<name>` → `.<name>.previous`, the download → `<name>`; Windows: runs the staged installer
`/S /UPDATE /D=<install dir>`, which moves the install into `previous\` — a running image may be renamed —
and installs), starts the new version with `--update-trial=<pipe>` and the start's own arguments, and waits
up to 60 s for `ok`, which the new version writes once its first frame is on screen. `ok`: the old exits
(the backup is removed; on Windows by the new version at its next start). No `ok`: the new version is killed
if it still runs, the old files go back and the old version carries on starting. One that **exited or
crashed** before its first frame is recorded in `failed.json` and never offered again; one that **ran but
showed no frame in 60 s** is inconclusive (a locked screen, a suspended session, a slow disk): it stays
staged and the next start tries again, and only the third such try in a row records it as failed
(`apply::TRIAL_TIMEOUTS`; electron-updater has no trial and keeps whatever it installed:
`docs/electron-quirks.md` #31). A failed version is said in About on a line of its own ("Version <v> didn't
start (<why>), so <old> was kept."), beside whatever the checks report, until About has been opened. The
wait is one blocking pipe read: no polling.

**Restart** (About's button, the chip) quits as `app.quit()` does, through the upload quit guard (Electron's
`before-quit` asks: "Keep uploading" calls the restart off), and starts this version again with
`--apply-update` alone: never the start's own arguments (an old `decibell://` link would open again;
electron-updater restarts with none).

## 7. Crash reports

`decibell-release/src/crash/` + `decibell-app/src/crash.rs`: `sentry.ts` and `lib/sentry.ts` without a
Sentry SDK.

**When** (Electron's three gates, its log lines): a packaged ship build ("[sentry] disabled (dev mode)"
otherwise), the Privacy toggle on (`crash_reporting_enabled`, default on, read from `config.json` at start:
a change applies at the next start, as Electron), a DSN baked (`resources/sentry.json`, from the
`SENTRY_DSN` secret). Otherwise nothing is installed — no hook, no handler, no socket ever. The install id
(`crash_reporting_install_id`, a random UUID) is generated and written into `config.json` like
`loadSentryBootConfig`, keeping every other field.

**What**: a **panic**. The release profile unwinds (as the Electron addon's: the core's guarded workers
catch a panic and carry on), and one panic hook, installed first thing in every build
(`crash::install_panic_hook`), decides by who catches (`decibell_panic::here`: the core's guarded threads,
its runtime's blocking pool, a section of ours run through `decibell_panic::catch`):
- **caught**: a report at level `error` (`handled: true`, tag `recovered`: `core-thread`, `runtime`,
  `guarded`), written and sent in the background without holding the panicking thread up, once per panic
  location and at most five per run; the unwind goes on to its catch and the app carries on;
- **nothing catches it** (the UI thread, GPUI's workers, our own threads, the core's unguarded threads and
  its runtime's async tasks): the envelope is written to `<profile>/crash-reports/<event id>.envelope`, sent
  within **2 s** (Electron's flush timeout, `@sentry/node`'s `shutdownTimeout`), and the process **aborts**,
  as the aborting profile did: no thread dies silently. The async tasks are fatal because tokio would
  swallow a detached one's panic (a half-alive app) and resume an awaited one's on the UI thread through
  `rt::run`, where unwinding GPUI's stack crashed the process (SIGSEGV in the release tests); `boot`'s
  `AbortOnUnwind` guard stays as a backstop for any other `resume_unwind` there.

What couldn't be sent goes at the next start (at most 10 kept, 30 days). A **native crash** (SIGSEGV / SIGBUS / SIGILL / SIGFPE / SIGABRT; on
Windows an unhandled SEH exception — a fault in a driver, like the NVIDIA one at exit): an
async-signal-safe handler writes a record (signal, faulting address, instruction pointer, the
`/proc/self/maps` line naming the library it is in, the build's ids), puts the previous handler back and lets
the crash proceed as before (Rust's stack-overflow message, the core dump); the record is sent as an
envelope at the next start. There is no out-of-process handler (Electron's crashpad is a process awake for
the app's life) and no minidump: a native crash is reported with one frame (its instruction pointer) and
the module it is in.

**The envelope**: one event, `platform: native`, `level: fatal`, `release: decibell@<version>`,
`environment: production`, `user.id` = the install id, Electron's tags (`platform`, `arch`, `os_release`,
`is_packaged`, the renderer's `connected_servers`) plus `install_kind`, `thread` and `panic_location`;
Sentry's contexts `os`, `app` (name, version, start), `device` (architecture, CPUs, memory) and, once the
window drew, `gpu` (the renderer's adapter: name, PCI vendor, driver; Linux); the exception (type `panic` or the
signal, the scrubbed message, mechanism unhandled) with the instruction addresses of the panicking thread
(`backtrace::trace`, unresolved) and this executable's `debug_meta` (ELF build id as Sentry's debug id; PE
timestamp + size, PDB GUID + age when there is one), so the reports symbolicate once the release's `.debug`
file is uploaded (`sentry-cli debug-files upload decibell-<v>-linux-x86_64.debug`: §11). No session
tracking, no performance tracing, no breadcrumbs, no request, no `server_name`, no IP
(`user.ip_address` is never set; Sentry's "Prevent storing IP" should stay on as for Electron).

**Scrubbing** (`crash/scrub.rs`) before anything is written: Electron's `beforeSend` only deletes
`user.ip_address` (its SDK sends no default PII and rewrites stack paths to `app:///`); a native panic
message is free text, so it keeps its shape and loses its data — quoted text (`{:?}` of strings: where
message content leaks) → `"<redacted>"`; URLs, e-mail addresses, IPv4 / IPv6 addresses, JWTs and long
base64 / hex runs → placeholders; the home directory → `~`; the OS user's name → `<user>`; the signed-in
account's name and every joined community's (`decibell_app::crash::watch_names`) → `<name>`; absolute
paths that aren't source files → `<path>`; source paths from the crate on; at most 1,024 characters.
Electron's "No component available" filter is Chromium's and has no counterpart.

**Transport**: the same blocking HTTPS client as the updater, allowed only the DSN's host; `POST
/api/<project>/envelope/` with `X-Sentry-Auth`; a 4xx other than 429 drops the report, anything else keeps
it for the next start. Nothing at rest: the sender thread exists while a report goes out.

## 8. Tests

- `cargo test -p decibell-release`: 39 tests (2026-11-27) — the updater's mode per install (deb, AUR,
  tarball, NSIS, a writable or read-only AppImage), a trial without a frame tried again (three in a row
  fail), the panic hook in a child process (caught panics on a guarded core thread, the runtime's blocking
  pool and a `decibell_panic::catch` section reported as recovered while the process carries on; any other
  ends it with SIGABRT and one fatal report), and before that versions, install stamps, the HTTP client (length, chunked,
  redirects, refused hosts, HTTPS with a test CA), the feed (signature with / without a key, tampering,
  another key, URL rules), the updater against a loopback fake GitHub (no update; available → downloading
  → downloaded → verified → staged; a tampered download refused, nothing left; a bad signature refused
  before anything is offered; resume after two cut connections with exact `Range`s; a download cut on every
  attempt resumes at the next check; notify-only; a failed version not offered again; one check at a time;
  none when disabled; **Electron's releases interleaved and `releases/latest` pointing at an `ev*` tag or a
  native one: never asked for**; no native release yet = no update), the apply supervisor with stand-in
  executables (starts → replaced; exits → rolled back, nothing left; hangs → killed, rolled back), scrubbing,
  envelopes, DSNs, the install id, and a real SIGSEGV in a child process leaving a record.
- `packaging/tests/release_e2e.py --binary <development release build>`: the same flows through the real
  binary (its updater states on stdout in development builds), the apply of a real binary on trial and the
  rollback of one that exits, and crash reports against a fake Sentry: one envelope per panic, scrubbed;
  none (and no connection) with the toggle off or no DSN; a segfault recorded and sent once at the next
  start.
- `packaging/tests/ship-isolated.sh <ship binary>`: the ship binary on a private D-Bus with a throwaway
  keyring and an `LD_PRELOAD` network logger (`netlog.c`) for 10 s.
- `packaging/check-ship.sh`: the binary-level checks every package runs first.

## 9. Measurements

See the tables below (this machine; filled by the packaging work, 2026-11-26). Install sizes are
`tools/perf/install-size.sh` / `install-size.ps1` figures, whose "MB" is 2^20 bytes (Electron's 417.0 MB
too); download and binary sizes are 10^6 bytes, with the byte counts beside them.

### 9.1 Size by crate (ship build, `packaging/size-by-crate.py`)

The ship binary of this branch (base `9605d9f`: without the branch head's `decibell-media` and the core's
audio work), built 2026-11-27 against the shared 93 MB FFmpeg prefix (whose files date from 2026-11-26 20:57,
before this target directory's first build, so `cargo clean -p ffmpeg-sys-next` had nothing to refresh),
profile `release` (opt-level 3, fat LTO, 1 codegen unit, abort on panic, as it then was: unwinding since
`wip/fix-app` adds 9.9 MB, §9.2): **79.6 MB stripped**
(79,590,608 bytes; `.text` 62.4 MB, `.rodata` 10.9 MB, `.eh_frame` + header 4.1 MB, `.data.rel.ro` 1.9 MB).
**On the branch head (`95b52d40`, 2026-11-27) the stripped ship binary is 90.65 MB** (90,654,928 bytes; the
CI build of the same commit 90.03 MB, 90,032,248 bytes, Ubuntu's toolchain): +9.93 MB from the unwinding
profile (§9.2), +1.1 MB from what merged since `9605d9f` (`decibell-media`, the core's audio work and the
rest). The breakdown below is still the one of `9605d9f` (not re-run on the head).
Its sized symbols (67.8 MB of it; the rest is section overhead and data without symbols), by crate:

| Share | Crate (Rust) or archive ([C]) |
|---|---|
| 18.4 MB | **the C codecs**: SVT-AV1 6.84 (the software encoder), libavcodec 6.36, dav1d 1.90, libswscale 1.78, libavutil 0.82, libavformat 0.40, libswresample 0.16, libavfilter 0.10 |
| 12.3 MB | GPUI and its stack: gpui 4.55, naga 1.33, harfrust 0.76, gpui_linux 0.63, wgpu_core 0.62, wgpu_hal 0.46, skrifa 0.42, accesskit_unix 0.40, usvg 0.38, read_fonts 0.38, wayland_client 0.33, taffy 0.29, … |
| 11.1 MB | ours: decibell_core 2.32, decibell_server_settings 1.42, decibell_ui 1.06, decibell_voice 0.81, decibell_model 0.64, decibell_chat_content 0.60, decibell_home 0.54, decibell_tex 0.53, decibell_shell 0.43, decibell_settings 0.35, decibell_composer 0.33, … **decibell_release 0.12** |
| 3.6 MB | `.eh_frame` (unwind tables: the crash reporter's backtraces need them) |
| 3.6 MB | D-Bus: zvariant 2.23, zbus 1.35 (serialisation generics, several interfaces) |
| 3.2 + 0.9 + 0.7 MB | Rust's `core`, `alloc`, `std` (monomorphised generics) |
| 1.5 MB | tokio |
| 1.2 MB | prost (the wire protocol's messages) |
| 2.5 MB | image decoders: image 0.79, zune_jpeg 0.53, image_webp 0.48, **exr 0.38, tiff 0.27** |
| 0.9 + 0.4 MB | rustfft + aec3 (voice processing) |
| 0.6 + 0.6 + 0.4 MB | openmls, ring, rustls |

Inside libavcodec: the VP9 software decoder 1.72 MB, H.264 1.33 MB, shared DSP 0.69 MB, AAC 0.31 MB, AV1
(parser / hwaccel glue) 0.18, VP8 0.15, HEVC 0.11 + its bitstream helpers 0.12; libavformat's MP4 demuxer
0.13 MB.

**Could go (listed, not changed: the FFmpeg prefix and GPUI's features are shared work):**
- `libavdevice`: 47 bytes reach the binary — `avdevice_register_all`, which `ffmpeg_next::init()` calls
  because the core keeps ffmpeg-next's `device` feature, registering nothing (the prefix is built with no
  device); `--disable-avdevice` would need that feature off (§9.5) and saves nothing but FFmpeg build time.
  `libavfilter`'s 0.10 MB is used: the VAAPI encoder's `scale` / `scale_vaapi` graph (`encoder_vaapi.rs`);
- GPUI enables every `image` format through Zed's workspace manifest (`vendor/zed/Cargo.toml`: `exr`,
  `tiff`, `dds`, `hdr`, `tga`, `pnm`, `qoi`, `ff`, `rayon`); the client decodes JPEG / PNG / GIF / WebP / BMP:
  **~0.7 MB** (EXR + TIFF and the rest) with a GPUI patch to that list;
- two font stacks: cosmic-text 0.19 (GPUI's) pulls harfrust 0.5 / read-fonts 0.37 / skrifa 0.40 / fontdb
  0.23 beside the newer harfrust 0.12 / read-fonts 0.41 / skrifa 0.44 / fontdb 0.24 (usvg's and ours):
  ~1–1.5 MB if one side moved;
- two RustCrypto generations (openmls' HPKE brings `sha2` / `digest` / `curve25519-dalek` 0.11 / 5.x beside
  the core's 0.10 / 4.x): the core's and OpenMLS' choice;
- the VP9 software decoder (1.7 MB) is the largest single decoder: attachment playback's; the second media
  pass adds VP9 hardware decode, which still needs the software fallback by the codec rule.
None of these is test-only code: the ship build's development code is gone (§9.2).

### 9.2 Levers

| Lever | Binary (stripped) | Effect | Startup / scroll |
|---|---|---|---|
| development flavour (`--features dev-local`), release profile, packed relocations | 86.62 MB | — | see §9.4 |
| **ship flavour** (no screens, self-tests, fixtures, probes, test hooks) | **79.59 MB** | **−7.03 MB** (−8.1 %) | same code on the app's path |
| **packed relative relocations** (`-z pack-relative-relocs`, `build.rs`) | (before: 82.25) | **−2.58 MB**: `.rela.dyn` 2.62 MB → 8.5 KB + `.relr.dyn` 31 KB; ~100,000 fewer relocations applied at every start | fewer pages touched at start |
| symbols stripped (`strip`, the packaging step) | (unstripped 130.66) | −51.1 MB: Rust symbols and the C libraries' DWARF (~39 MB); kept as the `.debug` file | none (never mapped) |
| **opt-level `s`** (profile `release-s`; development flavour, compared with the same at opt-level 3) | 64.55 vs 86.62 MB | **−22.1 MB** (−25 %): `.text` 62.4 → 47.1 MB; the C codecs keep their own `-O3` | first frame 188 ms (175–248, load 12.8 → 2.0) vs 170 ms (163–171, load ~1); scroll at 280 Hz, 1000 / 3000 px/s: frame interval p50 3.57 ms both, p99 3.80 / 3.89 vs 3.89 / 4.41 ms, but **the list's paint 456 / 416 µs p50, 1033 / 1036 µs p99 vs 260 / 232, 591 / 578 µs**, missed vsyncs 6 / 4 vs 3 / 2 of 2,239 |

| **thin LTO, 16 codegen units** (instead of fat LTO, 1 unit; development flavour) | 104.16 vs 86.62 MB | **+17.5 MB** (+20 %): `.text` 81.3 MB; link in 3 min instead of ~10 | first frame 149 ms (visible 147) vs 170–188 ms for fat LTO in the same hour (load 4–8: within the noise); scroll: paint p50 290 / 257 µs, p99 624 / 609 µs (fat: 260 / 232, 591 / 578), missed 1 / 0 |
| **`panic = "unwind"`** (since `wip/fix-app`, so the core's guarded workers recover as in Electron: §7; the architect's decision, its cost to confirm) — measured 2026-11-27 on one tree (`a643d906` + the panic policy), the abort build with `CARGO_PROFILE_RELEASE_PANIC=abort` | 90.48 vs 80.55 MB | **+9.93 MB** (+12.3 %): `.text` +6.41 MB (landing pads in every function that owns a value), `.gcc_except_table` +2.57 MB, `.eh_frame` +0.82 MB, `.eh_frame_hdr` +0.06 MB; **xz-compressed +3.05 MB** (24.78 → 27.83 MB) | no cost seen, at load average 8–13 (other builds): first frame at the sign-in page 184 ms (167–232) unwind vs 228 ms (216–268) abort, 6 warm runs each; idle private memory 73.0 vs 79.3 MB, private dirty 29.2 vs 28.8 MB, RSS 133.8 vs 140.1 MB (`measure.sh`, 20 s settle + 40 s): the same within the noise. Not taken back: `opt-level = "s"` on cold crates (below) would recover some of it |

**Decision: the ship profile stays at opt-level 3** (fat LTO, one codegen unit, abort). `s` is a quarter
smaller but the message list's paint costs ~1.75× as much per frame (it still fits a 280 Hz frame here, with
less headroom on a slower CPU), and startup is no faster: a smaller but slower binary is not a win. Fat LTO with one codegen unit stays too: 17 % smaller and ~10 % faster in the list's
paint than thin LTO. A middle way left open: `[profile.release.package.<cold crate>] opt-level = "s"` for code off the frame path (zbus /
zvariant, prost, tokio, openmls, rustls, hyper, accesskit, serde_json, regex), worth ~3–5 MB by the table
above; one build to measure it.

### 9.3 Assets

Everything ships **inside the executable**, read in place: the loader maps the binary, so an embedded asset
is a range of file-backed pages that become resident only when touched, and drop out again under memory
pressure (they are clean). No asset is copied to the heap to be used: GPUI's font loader takes the static
bytes as they are (`Cow::Borrowed` → `fontdb::Source::Binary`), the icons are `&'static [u8]` handed to the
SVG renderer, and the Twemoji pack is an index plus one separately deflated SVG per emoji, inflated only
when that emoji is first drawn. A directory of files would cost an `open` / `read` (and a heap copy) per
file and a few thousand inodes on disk; a separate pack file mapped at start would be the same pages the
executable already maps. Sizes in the binary:

| Asset | Source | In the binary | How it is read |
|---|---|---|---|
| UI fonts (`assets/fonts/static`, 17 faces) | 2.73 MB TTF | 2.73 MB, uncompressed | parsed in place on first use of a face |
| KaTeX fonts (16 faces) | 0.51 MB TTF | 0.51 MB | in place, when math is drawn |
| Twemoji (3,720 SVGs, 8.2 MB on disk) | `@twemoji/svg` 15.0.0 | **2.60 MB pack** (each SVG deflated alone) | index lookup, one inflate per emoji drawn |
| Emoji picker data (`native.json`, 433 KB) | `@emoji-mart/data` 1.2.1 | static Rust data (generated by the composer's `build.rs`, no parsing at run time) | in place, when the picker opens |
| Icons (226 SVGs) | lucide + hand-drawn | 86 KB | in place |
| Sounds (12 WAVs, 424 KB) | the renderer's | embedded by the core-audio work on the branch head (not in this tree) | decoded on first use |

Compressing the fonts in the binary (they are ~50 % compressible) would save ~1.4 MB of install size but
cost a heap copy of every face used (~1–2 MB private memory) and their decode time at start: memory and
startup come first, so they stay as they are.

### 9.4 The ship build against the targets

Taken 2026-11-27 holding the machine-wide build lock (load average 0.0–1.5), the stripped ship binary
`decibell-0.9.4` (§9.1), outside a package (updater and crash reports off, as in a package without a DSN), a
throwaway profile, no saved sign-in: the window shows the sign-in page. The app runs on a private D-Bus
without services (a ship build would otherwise put its at-rest key in the session keyring: §10). Electron's
numbers are HANDOFF §4's (0.9.4 on this machine); its startup and memory rows are taken signed in with
`#general` open, which the ship build cannot do against the test stack (it never honours `DECIBELL_CENTRAL`):
the development build's signed-in rows are HANDOFF §4's "Shell" table. The install and download rows were
re-measured on the branch head's ship build (`95b52d40`, unwinding, 2026-11-27, `packaging/linux/package.sh
--kinds tarball,deb`; the AppImage only in CI, which has the AppImage tools); the startup, memory, CPU, wakeup
and frame rows are still `9605d9f`'s (abort on panic): §9.2's unwinding comparison found no difference in
startup or memory.

| Target | Electron 0.9.4 | Target | Ship build |
|---|---|---|---|
| Install size (`tools/perf/install-size.sh` on the unpacked tarball) | 417.0 MB | ≤ 104 MB | **87.6 MB** on the head's ship build (14 files: the binary 86.5, the licences 1.1; on disk 87.7) — 0.21 × Electron; CI's build of the same commit 87.0 MB. (77.1 MB at `9605d9f` with abort on panic.) Windows: §9.5 |
| Download | — | — | head, here: tarball 26.5 MB (26,542,704 bytes, xz), `.deb` 27.7 MB (27,742,720; Installed-Size 90,881 KiB); CI (§10): tarball 26.3 MB, `.deb` 27.5 MB, AppImage 37.0 MB (squashfs, less compressed than the xz tarball), Windows installer 28.3 MB. (Tarball 23.2 MB and `.deb` 24.1 MB at `9605d9f`.) |
| Startup: launch → first frame presented (`tools/perf/startup.sh`, the app's `first-frame` marker; median of 5 warm runs, 1 discarded) | 671 ms (saved sign-in) | ≤ 224 ms | **159 ms** (158–176) at the sign-in page; the development build of the same commit: 170 ms (163–171) |
| Idle private memory (`tools/perf/measure.sh`, 20 s settle + 40 s) | 341.7 MB (`#general`) | ≤ 114 MB | **70.1 MB** at the sign-in page (private dirty 30.9, PSS 87.3, RSS 130.7; GPU memory 58.2 MB) |
| Idle CPU | 14.5 % / 0.5 % | ≤ 1.45 % | **0.012 %** of a core |
| Own wakeups at rest | 4,292 / s | ≤ 30 / s | **0.0 / s** (NVIDIA's `[vkps] Update` 4.0 / s, one unnamed driver thread 0.5 / s); 37 threads |
| Frames at rest (KWin's damage events; the app's own counters on `SIGUSR1`) | 276 / s | 0 | **0 / s** over 40 s (the app's counters: 3 frames drawn in the minute after its first 5 s, all during the settle; load 7–8 at that run, private memory 73.9 MB then) |

### 9.5 The Windows install

The dry run's staged install (run 46016294456, §10; what the installer puts in
`%LOCALAPPDATA%\Programs\Decibell Native`, less the uninstaller): **99.6 MB in 15 files** (104,488,403
bytes; `tools/perf/windows/install-size.ps1`). **The target is a quarter of Electron's Windows install,
which nobody has measured yet** (on the same machine: `tools\perf\windows\install-size.ps1
"$env:LOCALAPPDATA\Programs\decibell-electron-client"`). If it is as large as Electron's Linux install
(417.0 MB) the limit is 104.25 MB and this is 0.24 × Electron, 4.6 MB under; it is over if Electron's
Windows install is under 398.6 MB.

| File | Bytes | MB | Share | Imported by |
|---|---|---|---|---|
| `decibell.exe` | 73,023,488 | 69.64 | 69.9 % | — |
| `avcodec-62.dll` | 14,661,632 | 13.98 | 14.0 % | the exe, avformat, avdevice, avfilter |
| `SvtAv1Enc.dll` | 5,374,976 | 5.13 | 5.1 % | avcodec (`libsvtav1`) |
| `avfilter-11.dll` | 3,858,432 | 3.68 | 3.7 % | **avdevice** (below) |
| `avformat-62.dll` | 2,488,320 | 2.37 | 2.4 % | the exe (attachment playback), avdevice, avfilter |
| `dav1d.dll` | 1,817,600 | 1.73 | 1.7 % | avcodec (`libdav1d`) |
| `licenses/THIRD_PARTY_LICENSES.md` | 1,008,345 | 0.96 | 1.0 % | — |
| `avutil-60.dll` | 1,001,472 | 0.96 | 1.0 % | the exe and every FFmpeg DLL |
| `swscale-9.dll` | 750,592 | 0.72 | 0.7 % | **avfilter** (its `scale` filter); nothing of ours calls it on Windows (the core's swscale is the Linux encoder's) |
| `vcruntime140.dll`, `vcruntime140_1.dll` | 176,488 + 50,544 | 0.22 | 0.2 % | the exe and the MSVC-built DLLs (`_1`: C++ exception handling); the log lost which size is which file |
| `swresample-6.dll` | 128,512 | 0.12 | 0.1 % | the exe (attachment audio), avfilter |
| `avdevice-62.dll` | 74,752 | 0.07 | 0.1 % | **the exe** (below) |
| `fastfeat.dll` | 73,216 | 0.07 | 0.1 % | **SvtAv1Enc** (below) |
| `resources/install.json` | 34 | 0.00 | — | — |

The sizes are the run's (its staged listing lost the file names, so the names come from the same sizes in
the vcpkg step's `bin` listing and the walk's order; `package.ps1` now prints them). The importers are read
from the code and the FFmpeg and SVT-AV1 sources, not from that run, whose walk printed no importers (the
column lists only the certain ones): `dlls.py` now prints every importer, so the next dry run's `dlls: ship`
lines confirm or correct it.

**The three that look unused:**
- **`avdevice-62.dll` ← `decibell.exe`.** The core's Windows dependency is `ffmpeg-next = "8"`
  (`crates/decibell-core/Cargo.toml`), with ffmpeg-next's default features, `device` and `filter` among them
  (`cargo tree --target x86_64-pc-windows-msvc -e features -i ffmpeg-sys-next` on the ship build: they
  come from `decibell-core` alone; `decibell-video` and `decibell-media` ask for avcodec / avformat /
  swresample only). With `device` on, `ffmpeg_next::init()` calls `avdevice_register_all`, and the core
  calls `init()` (`encoder_probe::build_id`, the encoders), so the exe imports avdevice. On Linux the same
  call is the 47 bytes of libavdevice in §9.1. Nothing of ours opens a device through FFmpeg (capture is
  WGC / DXGI and WASAPI). The same DLL pulls in `AVICAP32.dll` (Windows' own, free: its `vfwcap` device).
- **`avfilter-11.dll` ← `avdevice-62.dll`.** vcpkg builds avdevice with its input devices, `lavfi` among
  them (`lavfi_indev_deps="avfilter"`), and FFmpeg's configure then links libavdevice against libavfilter
  (`enabled lavfi_indev && prepend avdevice_deps "avfilter"`). The exe calls nothing in it:
  `ffmpeg_next::init()` registers filters only before FFmpeg 5, and the core's one filter graph (the VAAPI
  encoder's) is Linux-only. FFmpeg's configure also links libavfilter against libswscale, libswresample,
  libavformat and libavcodec for the filters that use them (`scale`, `aresample`, `movie`, …), which is
  how **`swscale-9.dll`** gets in: the core calls swscale only in the Linux encoder (`encoder_linux.rs`),
  and nothing in the client's crates calls it.
- **`fastfeat.dll` ← `SvtAv1Enc.dll`: used.** SVT-AV1's global motion search finds corners with FAST
  (`Source/Lib/Codec/corner_detect.c` → `svt_aom_fast9_detect_nonmax`, from `global_me.c`); the overlay's
  svt-av1 port (vcpkg's `unvendor-fastfeat.diff`) links it from the separate `fastfeat` port instead of
  compiling SVT-AV1's own copy in. Dropping that patch would move the same code into `SvtAv1Enc.dll`: one
  file fewer, a few KB of PE overhead saved. Not worth a port change.

**Dropping avdevice and avfilter saves 3.93 MB of install (3.75 in the table's MB: 99.6 → 95.9 MB), and
with them `swscale-9.dll` if the next run's walk shows avfilter as its only importer: 4.68 MB (4.47; 99.6 →
95.2 MB)**. The installer's saving is not measured (LZMA, perhaps 1.5–2 MB). What it takes:
1. **The core's Windows dependency without `device` and `filter`**:
   `ffmpeg-next = { version = "8", default-features = false, features = ["codec", "format",
   "software-resampling", "software-scaling"] }` in `crates/decibell-core/Cargo.toml`'s Windows section (the
   Linux section keeps `filter`: the VAAPI encoder uses it). Then nothing imports avdevice and the DLL walk
   drops it, avfilter and whatever only avfilter imported, by itself. **Not made**: the core is shared with
   the Electron addon. It has to pass Electron's whole bar (CLAUDE.md: `npx napi build`, `smoke-load.cjs`,
   both crates' `cargo test --lib`) on Linux and on Windows (CLAUDE.md's Windows bar: the addon built and
   loaded there), the Windows Native Check (its addon job compiles the core against upstream
   `ffmpeg[nvcodec,amf,qsv]`; its gpui-client job builds and runs this client against the overlay),
   Electron's Windows package (electron-builder ships `native/*.dll`, whatever the build put there: the addon
   must still load from the installed app), this workflow's dry run (the `dlls: ship` lines, check-ship's and
   the installed app's `--version`) and, on Windows hardware, the owner's encoder checks
   (`crates/decibell-core/tools/verify-encoders.md`: the probe calls `init()`, which would no longer register
   devices).
2. Then, optionally, the vcpkg install without them (`ffmpeg[core,avcodec,avformat,swresample,swscale,
   nvcodec,amf,qsv,dav1d,svt-av1]` in this workflow and the Windows Native Check's gpui-client job): only a
   shorter FFmpeg build. **This alone fails the build**: with its `avdevice` feature on, ffmpeg-sys-next
   generates bindings from `libavdevice/avdevice.h` and, when vcpkg has none, from `/usr/include/...`
   (`build.rs`'s `search_include`), so it can't come before step 1. Nothing confined to the overlay or the
   client's crates removes the import: the feature is the core's, and a delay-load would only move the
   failure to run time.

**The larger Windows lever is FFmpeg's own build.** vcpkg's FFmpeg is a general build (every decoder,
encoder, demuxer and filter its features allow): the seven FFmpeg DLLs take 21.9 MB, against 9.2 MB for
the same libraries in the Linux binary, built `--disable-everything` with the client's list
(`tools/build-ffmpeg.sh`) and dead-stripped by the link. The overlay's `portfile.cmake` could take the
same list plus Windows' own parts (NVENC / AMF / Quick Sync encoders, D3D11VA / D3D12VA and NVDEC
hwaccels, `libsvtav1`, `libdav1d`, the attachment demuxers and decoders): it is this client's alone
(Electron installs upstream FFmpeg without the overlay). DLLs keep their exports and aren't stripped across
libraries, so expect less than the 12.7 MB difference; measure it. Not made: a component left out fails a
vendor path only at run time, on hardware the dry run doesn't have, so it needs the owner's Windows checks
per vendor (`docs/windows-owner-checks.md`) before it ships. `decibell.exe` itself (69.6 MB) is the Rust
code: about the Linux binary's 86.5 MB less its 17.5 MB of C codecs; §9.2's levers (cold crates at
opt-level `s`) apply to both.

## 10. Read-only and isolated runs

Results of 2026-11-26/27 on this machine (KDE Plasma 6.8 Wayland, RTX 4080).

**The release tests** (`packaging/tests/release_e2e.py`, a development release build `--features dev-local`
built from this branch, which has the test hooks; windows open for a few seconds per updater / apply case):

```text
PASS updater: no update: Idle → Checking → NotAvailable { checked_at: … }
PASS updater: available → downloading → downloaded, staged and verified: 29 states, last Downloaded { version: "9.9.9" }
PASS updater: never asks for releases/latest or Electron's files: …/native-latest/decibell-native.json, ….sig, …/native-v9.9.9/Decibell-9.9.9-x86_64.AppImage
PASS updater: a tampered file is refused, nothing staged: Error { message: "the download doesn't match its checksum" }
PASS updater: a bad signature is refused (test key baked): Error { message: "the update feed's signature doesn't match" }
PASS updater: resumes after a cut connection: ranges [None, 'bytes=1000000-', 'bytes=2000000-']
PASS updater: a tarball / package-manager install only says it is available: Idle → Checking → Available { version: "9.9.9" }
PASS apply: the new version starts on trial, says so, and replaces the old file
PASS apply: a version that doesn't start is rolled back and remembered: Error { message: "version 9.9.9 didn't start (it exited before showing a window (exit status: 3)), so 0.9.4 was kept" }
PASS crash: Privacy toggle off → nothing sent, no connection
PASS crash: no DSN baked → nothing sent, no connection
PASS crash: a segfault leaves a record and dies as SIGSEGV: exit -11, 1 record(s)
PASS crash: the next start sends the native crash, once: SIGSEGV at 0x8 in decibell
```

**2026-11-27 (`wip/fix-app`, the unwinding profile): 22 of 22** with a `dev-local` release build: the 14 above
(the failed-start case now reads the notice line) plus Check now checking again; Restart relaunching with
`--apply-update` alone although the start had an invite link; the failed-start notice outliving the first check
and marked read once About showed it (`update-notice-seen`); a panic nothing catches ending the process
(SIGABRT); one on the main thread the same, one fatal report; one in a `decibell_panic::catch` section and one
on the core runtime's blocking pool reported as recovered (level `error`, `handled`) while the app reached its
first frame / took more work; one in an async task of the core's runtime fatal (SIGABRT, one report).

The panic case, rerun with the names registered as a signed-in app does (`DECIBELL_TEST_CRASH_NAMES`; the
development `release-s` build of the same commit, which also aborts on panic):

```text
PASS crash: a panic sends exactly one envelope, scrubbed, with Electron's tags: value "cannot open <path> for <name>
     with token <token> at <ip>: "<redacted>"", tags {platform: linux, arch: x64, os_release: 7.3.6-1-cachyos,
     is_packaged: true, install_kind: tarball, panic_location: crates/decibell-release/src/crash/mod.rs:313,
     thread: decibell-test-panic}, leaks []
PASS crash: Privacy toggle off → nothing sent, no connection
PASS crash: no DSN baked → nothing sent, no connection
PASS crash: a segfault leaves a record and dies as SIGSEGV: exit -11, 1 record(s)
PASS crash: the next start sends the native crash, once: SIGSEGV at 0x8 in decibell
```

The panic message held the home path, the account's name, a JWT, an address and a quoted message; the
envelope carries none of them (the test greps its whole body), has `user` = the install id only, no
`server_name`, no breadcrumbs, the instruction addresses and the image's debug id. (In the first run the
account's name got through: that child panicked before any sign-in, when the scrubber cannot know the name.)

**About in each of the updater's states** (`settings-about-{up-to-date, checking, available-notify,
available-preparing, downloading, ready, error, disabled}`), captured with `decibell-capture --all-themes`
and paired with the Electron renderer's real `AboutTab` seeded with the same state
(`tools/electron-captures/pages/settings-about-*.tsx`, `pairs.mjs`): every state in every theme differs in
0.13–0.16 % of pixels (text anti-aliasing), console-split in 2.4 % (that theme's whole settings window, the
same in every state); the strings, buttons and colours are Electron's (`AboutTab.tsx`). The 56 pairs are
in `~/.cache/decibell-dev/packaging/captures/pairs/index.html` on the build machine.

**A packaged tree run read-only** (`packaging/tests/readonly-run.sh`; the tarball's layout with the same
development `dev-local` build, since the ship build has neither self-tests nor `--login`; bubblewrap binds the
tree read-only): `--selftest boot` PASS (17 bundled faces resolve), then `--login perf1` against the local stack:
`decibell: signed-in perf1`, `decibell: connected Daily Gaming`; the tree is unchanged afterwards.

**The ship binary, isolated** (`packaging/tests/ship-isolated.sh`: no saved sign-in, a private D-Bus with a
throwaway gnome-keyring, an `LD_PRELOAD` logger of `socket` / `connect` / `sendto` / `sendmsg` /
`getaddrinfo`, 10 s at the sign-in page): first frame shown; `[sentry] disabled (dev mode)` and
`[update] mode=Disabled` (a ship binary outside a package); sockets: Unix only — Wayland, the X11 socket,
the private session bus, the system bus — **no inet socket, no connection, no name lookup**; the
throwaway keyring holds **one item, label `Decibell`, `url decibell://e2ee-local-key/<profile>`**: the at-rest
key is created at the first start, before any sign-in (§11, item 10); the profile holds only
`instance.lock`, `instance.sock` and `video-decoders.txt`.

**The release workflow's dry run is green: run
[46016294456](https://github.com/sunkhan/decibell/actions/runs/46016294456) on `95b52d40`** (2026-11-27,
a push to `gpui-client`, the fourth round; the earlier ones failed on, among others, the Linux build's
system packages, the order of the Windows DLL copy and check, and `licenses.py` decoding as Windows' code
page). `PUBLISH` was false: no `publish` job, nothing baked, no release, tag or channel. What it proved:

- **Version**: 0.9.4, read from `electron-client/package.json`.
- **Linux** (Ubuntu 24.04): `tools/build-ffmpeg.sh` built the client's static FFmpeg 8.1.3 / dav1d 1.5.3 /
  SVT-AV1 4.2.0; `cargo test -p decibell-release` passed; the ship build linked with the workflow's package
  list; `check-ship.sh` accepted it (a ship build of 0.9.4: build id, no RPATH, only the allowed shared
  libraries, no development strings); `package.sh` stripped it to 90,032,248 bytes (build id `4cefcc53…`,
  symbols in a 48,413,568-byte `.debug`), wrote the licences (662 crates, 1,159 KiB) and built the tarball
  (26,337,260 bytes), the AppImage (36,956,664) and the `.deb` (27,533,732; Installed-Size 90,276 KiB, its
  Depends computed); the tarball holds the program, its `install.json`, desktop entry, icon and licences;
  `dpkg-deb` reads the `.deb`; the desktop entry validates; **the AppImage runs** (`--version` printed
  `decibell 0.9.4` through `APPIMAGE_EXTRACT_AND_RUN`, which needs no FUSE); the unpacked tarball is
  **87.0 MB in 14 files** (`install-size.sh`). The FFmpeg, dav1d and SVT-AV1 source archives (11,732,036, 1,217,030 and
  11,070,537 bytes) and `build-ffmpeg.sh` were attached. Artifact `gpui-linux`: 129,076,884 bytes.
- **The AppImage tools** (no pins set, so the dry run printed them): appimagetool sha256
  `e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03`, type-2 runtime sha256
  `617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46` (GitHub's `continuous` builds as
  fetched that day; §11, item 3).
- **Windows** (`windows-latest`): vcpkg at `e5a1490e` with this client's overlay built FFmpeg 8.0.1 with
  NVENC / AMF / Quick Sync, dav1d and SVT-AV1 4.2.0; `cargo test -p decibell-release` passed; the ship build
  linked (icon and version resources, GPUI's manifest); the DLL walk shipped 12 DLLs (ten from vcpkg, the
  two Visual C++ runtime files from Visual Studio 18's MSVC 14.52 redistributable) and found nothing missing;
  `check-ship.sh` (Git for Windows' bash) accepted the staged exe: no development strings, `--version` with
  every imported DLL loading, the GUI subsystem; licences 540 crates (984 KiB); **NSIS built
  `Decibell-0.9.4-x64-setup.exe`, 28,301,700 bytes**; `test-install.ps1` installed it silently into a
  temporary folder, found the files, the `decibell://` keys and the Apps & features entry, **the Start menu
  shortcut's AppUserModelID `com.decibell.native`**, ran `decibell 0.9.4` from the install, uninstalled
  silently and found nothing left; the staged install is **99.6 MB in 15 files** (§9.5). Artifact
  `gpui-windows`: 28,295,887 bytes.
- **Not proved by a dry run**: the `publish` job (the feed, its signature, `gh release create
  --latest=false`, the channel, the `releases/latest` guard: tags only; the guard's script was run here
  against a stand-in `gh` answering an `ev*` tag, a `native-*` tag, a `v*` tag, an empty answer and an error);
  the app beyond `--version` on Windows (the owner's checks); an AppImage updating itself on a desktop;
  the Windows install size against its target (§9.5).

Changed since that run (this round; the next dry run checks them): the package checks also read each
package's `install.json` (kind and version; the AppImage's through `--appimage-extract`) and the `.deb`'s file
list; the vcpkg step fails on a failed `git fetch` / `checkout` / bootstrap (pwsh doesn't stop on a native
command's exit code: a failed checkout would have built from the runner's own vcpkg, unpinned, and passed);
the install-size step runs `install-size.ps1` unconditionally (it passed with a message when the script
was missing); the guard fails when it can't read `releases/latest` (it passed) and on any latest that
isn't an `ev*` tag (it failed only on `native-*`); `dlls.py` prints each DLL's size and importers; `package.ps1` lists the staged files with their names (the run's listing printed sizes only).

## 11. Decisions and work for the owner

1. **The tag pattern and version rule**: `native-v<VER>`, `VER` = `electron-client/package.json`'s version at
   the tagged commit; the channel tag `native-latest` (created by the first publish, a pre-release). Say if
   another pattern is wanted (the workflow, `feed.py`'s release page and `DECIBELL_UPDATE_CHANNEL` change
   with it).
2. **The signing key** (§6): make it, set `UPDATE_PUBLIC_KEY` (variable) and either `UPDATE_SIGNING_KEY`
   (secret) or sign by hand. Until then feeds are unsigned and trusted as Electron trusts its own.
3. **Pin the AppImage tools.** The green dry run (§10) printed, for GitHub's `continuous` builds as fetched on
   2026-11-27:

   | Repository variable | Value |
   |---|---|
   | `APPIMAGETOOL_SHA256` | `e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03` |
   | `APPIMAGE_RUNTIME_SHA256` | `617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46` |

   Where: github.com/sunkhan/decibell → **Settings → Secrets and variables → Actions → the Variables tab** →
   New repository variable, once per name (variables, not secrets: the workflow reads `vars.…`; a secret of
   that name is never read). Or `gh variable set APPIMAGETOOL_SHA256 --repo sunkhan/decibell --body <value>`,
   the same for the runtime. Once set, every run (dry runs too) refuses a download with another hash, and a
   tag run refuses to package without both. `continuous` is rebuilt upstream from time to time, so these
   pins will one day fail a run loudly: then either check the new build and pin the hash the run printed, or
   set `APPIMAGETOOL_URL` / `APPIMAGE_RUNTIME_URL` to a numbered release's file (same Variables tab) and
   pin that file's hash, which the next dry run prints.
4. **Publishing**: push the first `native-v<VER>` tag when the client should reach users; the workflow
   creates the release (never "latest") and the channel. Nothing was published from this work.
5. **The project's licence**: the repository has no `LICENSE` file; `aur/PKGBUILD` (Electron) says MIT,
   `crates/decibell-core/Cargo.toml` says Proprietary. The LGPL obliges whoever ships the binary to allow
   modification for the user's own use and reverse engineering to debug it (§4): add the licence, and the
   packages will install it (`licenses/`, the `.deb`'s `copyright`, the PKGBUILD's `license=`).
6. **The AUR package**: `decibell-native-bin` (conflicts with `decibell-bin`), pushed by the owner as for
   `decibell-bin` (`makepkg --printsrcinfo | diff .SRCINFO -` passes); at the switch-over it could take over
   the name `decibell-bin`.
7. **Windows naming while both clients ship**: install folder and shortcut "Decibell Native",
   AppUserModelID `com.decibell.native`, uninstall key `DecibellNative` (`decibell.nsi`,
   `APP_USER_MODEL_ID`). At the switch-over they can take Electron's (`Programs\decibell-electron-client`, the
   shortcut "Decibell", `com.decibell.app`), which also moves existing pins. **Code signing**: neither client is signed;
   SmartScreen warns on a new unsigned installer. An Authenticode certificate would be applied after
   `makensis` (`signtool sign` on `decibell.exe` before packing and on the installer).
8. **How often to check**: decided 2026-12-05 (a24 (9)): `RECHECK_EVERY = Some(6 h)` with one stored timer and
   wall-clock wake handling (`WAKE_CHECK_DELAY = 30 s`, the least a wake ever waits; "When" above).
9. **Crash report symbolication**: upload each release's `decibell-<v>-linux-x86_64.debug` (a release /
   workflow asset) with `sentry-cli debug-files upload` (needs `SENTRY_AUTH_TOKEN`, as Electron's source
   map step); keep Sentry's "Prevent storing IP" on. Windows builds write no PDB (`debug = false`); for
   symbolicated Windows reports build with `debug = "line-tables-only"` and upload the `.pdb`.
10. **The at-rest key is created at the first start** (before any sign-in), in the OS keychain, by both
    clients (`decibell_model::core::start` → `KeychainKey::load`; Electron's `loadOrCreateE2eeLocalKey`).
    Measured with the ship build on a private keyring (§10): one item "Decibell" after 10 s at the
    sign-in page. Say if it should wait for the first sign-in.
11. **Moving Electron users to the native client** (not decided here). Electron's updater can only install
    what its `latest*.yml` names, from the release flagged latest. Options:
    - **A last Electron release that points the way**: an `ev*` release whose app shows "Decibell is now a
      native app" with a link (or, on Windows / AppImage, downloads the native installer / AppImage and
      starts it). Needs Electron UI work and one more Electron release; afterwards native releases may
      become latest (drop `--latest=false` and the guard).
    - **Let Electron's updater install the native client**: a release flagged latest whose `latest.yml` names
      the native NSIS installer (electron-updater runs NSIS installers with `/S`, which this one accepts) and
      whose `latest-linux.yml` names the native AppImage (electron-updater replaces the AppImage file).
      Automatic for Windows and AppImage users; `.deb` / `.pacman` / AUR users only see "available". Needs
      careful testing (electron-updater's arguments, the Electron install left behind on Windows, data
      migration from Electron's profile — its own `userData` folder — to this client's `~/.config/decibell`).
    - **Side by side for a while** (what the workflow does now): both clients release under their own
      tags, Electron's stay "latest", users switch by hand; Electron's last release says so.
    In every case: what happens to `releases/latest` (Electron's until its last release), the AUR names
    (`decibell-bin` → native?), and the profile (the native client starts with a fresh one).
12. **Size levers left on the table** (§9): the items listed there under "could go".
13. **The Windows install against its target** (§9.5): 99.6 MB, against a quarter of Electron's Windows
    install, which needs measuring on the same Windows machine (`tools\perf\windows\install-size.ps1
    "$env:LOCALAPPDATA\Programs\decibell-electron-client"`): under it if Electron's is 398.6 MB or more. If it
    is over: the core's Windows FFmpeg dependency without `device` / `filter` drops avdevice and avfilter
    (and probably swscale): 3.9–4.7 MB, a change to the shared core with Electron's bar (§9.5); trimming the
    overlay's FFmpeg build to the client's codec list is the larger lever, checked per vendor on Windows
    hardware.

## 12. macOS (Apple Silicon)

Decibell ships natively on Apple Silicon (`aarch64-apple-darwin`, macOS ≥ 12.3, `-C target-cpu=apple-m1`).
Intel (`x86_64`) and Universal binaries are not built.

### Bundle & packages (`packaging/macos/`)

`packaging/macos/package.sh` builds from one ship binary (`cargo build --locked --release --target
aarch64-apple-darwin -p decibell-app --no-default-features --features ship`):

```sh
packaging/macos/package.sh \
  --binary target/aarch64-apple-darwin/release/decibell \
  --out target/packages \
  [--resources target/resources] \
  [--kinds app,zip,dmg]
```

| Output | Default | Layout / purpose |
|---|---|---|
| `Decibell.app` | with `--kinds app` | Signed macOS application bundle |
| `Decibell-<v>-macos-arm64.zip` | yes (`zip,dmg`) | `ditto -c -k --sequesterRsrc --keepParent` archive of `Decibell.app`; consumed by the `macos-arm64-app` self-updater |
| `Decibell-<v>-macos-arm64.dmg` | yes (`zip,dmg`) | UDZO (`zlib-level=9`) disk image holding `Decibell.app` and an `/Applications` symlink for drag-and-drop install |
| `decibell-<v>-macos-arm64.dSYM.zip` | when DWARF present | Detached symbols extracted via `dsymutil` before `strip` (not shipped inside the `.app`) |

`Decibell.app` layout:

- `Contents/Info.plist` (rendered from `packaging/macos/Info.plist.in` with `@VERSION@` from
  `gpui-client/VERSION`, validated with `plutil -lint`): `CFBundleIdentifier = com.decibell.native`,
  `LSMinimumSystemVersion = 12.3`, `CFBundleURLTypes` for `decibell://`, `NSMicrophoneUsageDescription`,
  and `NSScreenCaptureUsageDescription`.
- `Contents/PkgInfo` (`APPL????`).
- `Contents/MacOS/decibell` (stripped ship executable).
- `Contents/Resources/Decibell.icns` (copied from `assets/app/icon.icns`, falling back to `sips` +
  `iconutil` from `assets/app/icon.png`).
- `Contents/Resources/install.json` (`{"kind":"macos-app","version":"<v>"}`),
  `Contents/Resources/THIRD_PARTY_LICENSES.md` (from `packaging/licenses.py --target aarch64-apple-darwin
  --c-licenses vendor/ffmpeg`), and optional `Contents/Resources/gifs.json`.

### Mach-O ship checks (`packaging/check-ship.sh`)

Before packing, `check-ship.sh` verifies the development strings, `--version`, and Darwin Mach-O rules:

- `lipo -archs` equals `arm64` (Apple Silicon only, rejecting `x86_64` or Universal slices);
- `otool -l` contains `LC_UUID` and does **not** contain `LC_RPATH`;
- `otool -L` references **only** `/System/Library/Frameworks/` or `/usr/lib/` (rejecting
  `/opt/homebrew/`, `/usr/local/`, `/System/Library/PrivateFrameworks/`, `@rpath/`, and `@loader_path/`).

### Self-updater (`macos-arm64-app`)

`packaging/feed.py` publishes `"macos-arm64-app": "Decibell-{v}-macos-arm64.zip"`. When installed in a
writable location such as `/Applications/Decibell.app` (and not running under App Translocation), the
updater downloads and verifies the `.zip` (Ed25519 signature when `UPDATE_PUBLIC_KEY` is baked, plus
SHA-512 and size), unpacks the new bundle on restart/next start, swaps `Decibell.app` keeping a backup,
and runs the same 60 s `--update-trial` + rollback flow as Linux AppImage and Windows. If the bundle sits
on a read-only volume (e.g. launched straight from a mounted `.dmg`) or is App Translocated, the updater
falls back to notify-only.

### CI job (`macos-latest`)

`.github/workflows/gpui-release.yml` runs a `macos` job on `macos-latest` with
`MACOSX_DEPLOYMENT_TARGET=12.3` and `RUSTFLAGS="-C target-cpu=apple-m1"`. It fetches and patches GPUI,
builds the cached static LGPL FFmpeg prefix via `tools/build-ffmpeg.sh` (VideoToolbox hwaccels +
`h264_videotoolbox`/`hevc_videotoolbox` + `dav1d` + `SVT-AV1`), fetches assets, runs
`cargo test --locked -p decibell-release`, builds the ship binary, optionally imports a Developer ID
certificate, runs `packaging/macos/package.sh`, smoke-checks both the `.zip` (`ditto`, `plutil -lint`,
`install.json`, `Decibell.icns`, `THIRD_PARTY_LICENSES.md`, `--version`, `codesign --verify`, bundle
size) and the `.dmg` (`hdiutil attach`, `/Applications` symlink, `codesign --verify`, `--version`,
`hdiutil detach`), and uploads `gpui-macos` (`*.dmg`, `*.zip`).

### Code signing, notarisation, and unsigned Gatekeeper installs

Stripping a Mach-O binary invalidates the linker signature, and Apple Silicon macOS terminates Mach-O
executables with invalid or missing signatures with `SIGKILL`. `package.sh` therefore always signs
`Decibell.app` and checks `codesign --verify --deep --strict`:

- **Signed + notarised** (when `APPLE_SIGNING_IDENTITY` is set; CI imports `APPLE_CERTIFICATE_P12` +
  `APPLE_CERTIFICATE_PASSWORD` into a temporary keychain): signs `Decibell.app` with `--options runtime
  --timestamp --entitlements packaging/macos/entitlements.plist` (`com.apple.security.device.audio-input`),
  signs the `.dmg`, and when `APPLE_NOTARY_KEY_PATH` / `APPLE_NOTARY_KEY_ID` / `APPLE_NOTARY_ISSUER_ID`
  (CI secrets `APPLE_NOTARY_KEY_P8`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`) are set, runs
  `xcrun notarytool submit ... --wait` and `xcrun stapler staple`.
- **Unsigned / ad-hoc** (when those secrets are unset): `codesign --force --deep --sign -` signs the
  bundle ad-hoc so it runs on Apple Silicon, but Gatekeeper flags quarantined downloads from the internet.
  After dragging `Decibell.app` to `/Applications`, users clear quarantine once before first launch:

  ```sh
  xattr -dr com.apple.quarantine /Applications/Decibell.app
  ```

  Alternatively, try opening `Decibell.app`, then allow it under **System Settings → Privacy & Security →
  Open Anyway**. Always copy `Decibell.app` into `/Applications` before launching so macOS does not run
  it under read-only App Translocation.
