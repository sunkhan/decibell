# Decibell — project guide for Claude Code

Decibell is a self-hostable, Discord-like chat app: text channels, voice, screen
streaming, DMs, communities people host on their own machines. Read this first;
deeper docs are linked at the bottom.

## Tiers and where they live

| Tier | Path | Stack |
|---|---|---|
| Community server (one per hosted community) | `src/community/` | C++20, Boost.Asio single io_context/thread, SQLite (WAL) |
| Central server (accounts, DMs, friends, community index) | `src/server/` | C++20, Boost.Asio, Postgres via libpqxx, Ed25519 JWTs |
| Client | `electron-client/` | Electron; React + zustand + Tailwind v4 renderer; thin Rust napi-rs addon (`electron-client/native/`: `init`, the napi event sink, the `#[napi]` commands) over the shared core |
| Shared native core | `crates/decibell-core/` | Rust lib (tokio, prost): connections + packet routers, voice / UDP media, capture + encode, all E2EE, hotkeys, settings; reaches the UI only through the `events::EventSink` a client installs. No root Cargo workspace: each client builds it by path with its own `Cargo.lock` / `target/` |
| Native client (in progress, branch `gpui-client`) | `gpui-client/` | Rust + GPUI (Zed's UI framework, pinned commit) over the shared core; replaces Electron once it reaches parity |
| Wire contract | `proto/messages.proto` | Shared by C++ (protoc) and Rust (prost via `crates/decibell-core/build.rs`) |
| Community e2e harness | `src/community/tests/` | Standalone build + Python black-box tests (see its README) |
| Central e2e + load harness | `src/server/tests/` | Standalone build against a bundled PostgreSQL 16 + Python tests, `load.py` (see its README) |

`tauri-client/` and `src/client/` are the retired Tauri-era client — don't build on them.
**The Electron client is abandoned** (owner, 2026-12-02: "We are abandoning Electron, it not building correctly
is not an issue"). The native client in `gpui-client/` is the client. On `gpui-client` the Electron steps of the
verification bar (renderer typecheck, `npx napi build`, the smoke load, the addon's tests) no longer gate a
change, including changes to `crates/decibell-core`, and the addon is not kept building against the core (on
2026-12-02 it did not: a stale lock and an `f32` in a napi value, `api/voice.rs`). `electron-client/` and the
sections of this file about its renderer stay as the record of how each ported feature behaved, and the released
Electron 0.9.4 stays the baseline the resource targets were set against. **The final quiet-desktop comparison
run against Electron is cancelled** (owner, 2026-12-04: "Cancel this. We did some fundamental changes that broke
the Electron compilation and it doesn't matter since we're abandoning it anyways."): don't run it and don't build
Electron for it; a side-by-side table is no longer owed. The last numbers taken of both clients are the short,
indicative ones in `tools/perf/results/compare-quick.md` and `gpui-client/HANDOFF.md` §4. The native client's own
resource rules (below: no polling timers, no frames while nothing changes, no per-frame allocation on hot paths)
stand as before. Not decided here: what happens to Electron releases from `main` and how its users move over
(`gpui-client/PACKAGING.md`).
**The native client is GPUI, not Qt** (owner, 2026-11-26): `gpui-client/`, built on the `gpui-client`
branch. It was built for full parity with the Electron client (`gpui-client/PARITY.md`); since 2026-12-02 it
also has features Electron never had (below, and `docs/FEATURES.md` rows marked native only). Read `gpui-client/HANDOFF.md` when resuming it; the design record is
`docs/superpowers/specs/2026-11-26-gpui-native-client-design.md`, the parity checklist
`gpui-client/PARITY.md` (one row per `docs/FEATURES.md` row). `qt-client/` is the set-aside Qt spike:
its measurements, tools (`tools/perf/`) and the toolkit-neutral parts of its design (targets, core
split, threads, what replaces Electron's services) still hold, but don't build on its code.
`ARCHITECTURE.md` §7.3 maps what the shared core gives a client and what Electron's side did that a
native client replaces.
`.github/workflows/release.yml` is the dead Tauri workflow (fires on `v*` tags); the live
one is `electron-release.yml` on `ev*` tags.

## Wire-contract rule (bites every feature)

Any change to `proto/messages.proto` must be carried through all three sides:
1. **Community**: `src/community/tests/setup_deps.sh` regenerates the C++ pb into the deps
   dir; the tracked `src/common/proto/messages.pb.*` are stale and regenerated at build time.
2. **Central**: same protoc regen on the host (it is built on the Hetzner box, not locally).
3. **Rust**: `npx napi build` regenerates prost (core's `build.rs`). Prost struct literals are
   **exhaustive** — every `ChannelMessage { .. }` / `DirectMessage { .. }` literal in
   `crates/decibell-core/src` and `electron-client/native/src` must gain any new field or the build
   fails. Renderer payload types are hand-written in `electron-client/src/types/index.ts`; mirror new
   fields there.
- napi args: fields declared non-`Option` in Rust (e.g. `beforeId`) are **required** at
  runtime — omitting them from an `invoke()` fails silently-ish. Large `i64` event fields
  can arrive as `BigInt`; coerce with `Number()` at the listener.

## Verification bar (do all that apply before committing)

```sh
# Renderer typecheck (0 errors expected)
cd electron-client && npx tsc -p tsconfig.web.json --noEmit
# Native (also regenerates prost + index.d.ts; builds crates/decibell-core by path)
cd electron-client/native && npx napi build --platform --js index.js --dts index.d.ts
# The addon loads, inits, emits through the event sink and shuts down, outside Electron (no network)
cd electron-client/native && node scripts/smoke-load.cjs
# Native unit tests: the core's (transport / crypto / STUN / punch / voice sim), then the napi crate's
cd crates/decibell-core && cargo test --lib
cd electron-client/native && cargo test --lib
# Community server build + e2e (proto regen included) — see src/community/tests/README.md
cd src/community/tests && D=/tmp/decibell-deps && ./setup_deps.sh "$D" ../../.. \
  && ./build.sh "$D" ../../.. "$D/community_server" \
  && DECIBELL_E2E_PB="$D/pb" DECIBELL_E2E_SERVER="$D/community_server" DECIBELL_E2E_RUN="$D/run" python3 e2e.py
# Central server build + e2e against a bundled PostgreSQL — see src/server/tests/README.md
cd src/server/tests && D=/tmp/decibell-central-deps && ./setup_deps.sh "$D" ../../.. \
  && ./build.sh "$D" ../../.. "$D/central_server" \
  && DECIBELL_E2E_PB="$D/pb" DECIBELL_E2E_SERVER="$D/central_server" DECIBELL_E2E_RUN="$D/run" "$D/pgvenv/bin/python" -I e2e.py
# Central is multi-threaded: after touching src/server, also run the suite under ThreadSanitizer and
# AddressSanitizer + UBSan (README §Sanitizers; both must report nothing)
```
`crates/decibell-core` has its own `.cargo/config.toml` (pkg-config at `electron-client/native/vendor/`'s
static FFmpeg, built by the addon's `scripts/build-ffmpeg-linux.sh`) and its own `Cargo.lock`, which only
serves its tests and CI's check: it is the addon's lock trimmed, same versions. After a dependency change,
update the addon's lock, then re-seed core's: in `crates/decibell-core`,
`cp ../../electron-client/native/Cargo.lock . && cargo metadata --format-version 1 >/dev/null`.
For a change that could move central's capacity (threads, locks, per-connection memory, the login
path), rerun `src/server/tests/load.py` (see its README section) and compare with the numbers in the
review log.
The system has no libpqxx/boost/jwt-cpp, so IDE diagnostics on `src/server/*` are header
noise; the central harness builds against its own copies (libpqxx 7 + pgserver's PostgreSQL
16 / libpq). A central schema change bumps `central_schema` and gets a migration check: build
the pre-change binary and pass it as `DECIBELL_E2E_SERVER_OLD`. GCC trap seen in production: a
generic lambda (`const auto&`) calling `row[i].as<T>()` needs the `template` keyword — use plain
range-for loops instead. New community e2e checks go in `e2e.py`; per-session message rate
limit is 10 burst / 3 per s, so seed bulk rows via `sql(...)`, not `CHANNEL_MSG`.

**On Windows** (setup: `electron-client/HANDOFF.md` §6.1): the typecheck, `npx napi build` and
`cargo test --lib` (both crates) run natively (and `cargo test` then covers the `cfg(windows)` code CI only
compile-checks). The server harnesses are bash + g++ + Python + a bundled PostgreSQL: run them in WSL2
or on the Linux box. Native code that is Linux-only (PipeWire, portal, X11, Wayland idle) can't be built
there. **On Linux**, a change to `cfg(windows)` code is verified by the Windows Native Check workflow:
push, wait for it to go green, then tag (HANDOFF §5.15).

## Workflow conventions

- Commit and push straight to `main` after the verification bar passes (feature-sized
  commits). Use a branch for multi-commit refactors that would leave `main` half-migrated.
- Each shipped feature/fix gets an entry in `docs/reviews/2026-08-23-community-server-review.md`
  (the running review + feature log). Design docs go in `docs/superpowers/specs/`.
- Release: bump `electron-client/package.json` (the only version site), push, tag
  `ev<VER>` → "Electron Release" workflow (~30–40 min, all platform assets). Then the AUR
  bump: `aur/PKGBUILD` + `aur/.SRCINFO` (checksums are SKIP), verify with
  `makepkg --printsrcinfo | diff .SRCINFO -`, push to `main`, then push the same two files
  to `ssh://aur@aur.archlinux.org/decibell-bin.git` (`master`). Git identity is not set
  globally — pass `-c user.name='sunkhan' -c user.email='gunhanserhat@gmail.com'`.
  Release builds bake two secrets into `resources/`: `SENTRY_DSN` → `sentry.json` and
  `GIF_API_KEY` (+ the `GIF_API_PROVIDER` variable, default `klipy`) → `gifs.json`. A dev
  checkout uses a gitignored `resources/gifs.json` or the two env vars for GIF search (HANDOFF
  §5.9a); crash reporting only runs in packaged builds.
- **While both clients ship, a native-client release must never become the repository's "latest" release**
  on GitHub. The Electron updater (electron-updater, `provider: github`, no pre-releases) asks
  `github.com/sunkhan/decibell/releases/latest` for the latest tag and reads `latest*.yml` from that
  release: a native release flagged latest breaks auto-update for every Electron install
  ("Cannot find latest.yml in the latest release artifacts"). Create native releases with
  `make_latest: false` (`gh release create --latest=false`), check `releases/latest` afterwards, and repair
  by re-flagging the newest `ev*` release. The native updater finds its own releases by its own tags, never
  `releases/latest`. How Electron users move to the native client at switch-over is an open owner decision
  (`gpui-client/PACKAGING.md`).
- Durable knowledge goes in the repo (gotchas in HANDOFF §5, owner decisions in this file), not only
  in Claude's auto-memory: the owner works from more than one machine (Linux and Windows), and the
  memory folder stays on the machine that wrote it.
- Wire changes that add a **community→client** packet or field ship client-first safely
  (older clients ignore them); anything central must *populate* (e.g. the invite preview
  fields) waits for the Hetzner rebuild — the client degrades gracefully until then.
- **Pre-1.0: no backward compatibility** (owner, 2026-10-04): the owner hosts the only community
  server, so wire and limit changes move client and servers together without version-skew fallbacks or
  capability negotiation. Two limits: releases ship the client days before the servers are rebuilt, so a
  new client must degrade against the previous servers and **never act destructively on a field an
  older server omits** (proto3 reads it as 0; the 2026-10-28 `before_id == 0` incident wiped loaded
  history); and from the 1.0.0 tag on, mixed versions are real again.

## Standing decisions (don't "fix" these)

- Server-mute stops a member talking but their stream keeps its audio — intentional. Same for
  a member without SPEAK.
- **Global hotkeys see bound keys only** (owner, 2026-10-10: listening to every key "gives keylogger
  vibes"). Never propose keyboard hooks (`WH_KEYBOARD_LL`, Raw Input, CGEventTap, XInput2 raw, XRecord,
  evdev). Allowed: desktop shortcut services (the GlobalShortcuts portal, macOS accelerators), passive
  grabs on exactly the bound combos, per-key state queries (`GetAsyncKeyState`) for the watched keys;
  listener threads exist only while a binding does, and the UI says what each platform reads (X11
  polls `XQueryKeymap` while an ordinary-key push-to-talk is held). On Windows (owner, 2026-11-07): press
  actions (mute, deafen, leave, answer, decline) are `RegisterHotKey` system hotkeys on exactly the bound combo, so
  that combo no longer reaches other apps (as on X11); push to talk / mute stay `GetAsyncKeyState`-polled every 20 ms
  and still reach apps; bare typing keys, mouse buttons and modifier-only combos stay polled. Design:
  `docs/superpowers/specs/2026-10-10-global-hotkeys-design.md`.
- **Native client: GPUI, judged by resources first** (owner, 2026-11-26; design
  `docs/superpowers/specs/2026-11-26-gpui-native-client-design.md`). The point of leaving Electron is a
  leaner client: far less RAM, and low CPU, GPU, wakeups, startup time and install size. Every design
  choice in `gpui-client/` is judged by those, measured with `tools/perf/` against the Electron client
  on the same machine (targets: the Qt design's §3 ratios). No polling timers, no frames rendered while
  nothing changes, no per-frame allocation or copy on hot paths; a feature that breaks a target isn't
  done. **The GPU driver's own memory doesn't fail the RAM target** (owner, 2026-11-26: using the GPU
  matters more than the ~60 MB a Vulkan driver costs any process on NVIDIA): the target stays ≤ 1/3 of
  Electron's idle private memory and the total is always reported first; if the total is over, the
  driver's share (measured with a minimal Vulkan window on the same driver) is reported beside it and
  the row is judged on what is ours, as the wakeup target already does with driver threads. Never drop
  hardware rendering or decode to save that memory. GPUI is pinned to one Zed commit (`gpui-client/GPUI_PIN`, patches in `gpui-client/patches/`):
  read its source instead of trusting memory, and never copy from Zed's other crates (mostly GPL).
  Protocol, media and crypto stay in `crates/decibell-core`. (Until 2026-12-02 anything touching it had to pass
  Electron's whole bar too; Electron is abandoned, so it must pass the core's own tests and the native client's.) The client is tested against the local stack
  (`tools/dev/local-stack.sh`) with test accounts, never the owner's account or the live servers.
- **Audio and video quality outrank resource savings in the media path** (owner, 2026-11-26: "absolutely no
  audio popping; top-notch audio and video quality"). Never stop, pause or restart capture, processing
  (AEC / NS / AGC / gate), the mixer, the output stream or a device stream to save wakeups or CPU, and
  don't change when samples are produced, consumed or handed to a device; the device-clock wakeups of a
  live voice session are accepted. Savings come only from what doesn't touch samples (blocking socket
  reads instead of polling, threads that exist only while they have work, no allocation per packet).
  Any change that could alter audible output needs a sample-exact test **and** the owner's two-person
  listening test before it counts as done; it can't be judged by ear in an agent session.
- **Video codecs: hardware on every vendor, software only as the last resort** (owner, 2026-11-26). Screen
  share encode and stream decode use the GPU's codec on **NVIDIA, AMD and Intel, on Linux and Windows**,
  integrated GPUs with a working hardware codec included (Intel Quick Sync, AMD APUs); only a machine with
  no usable hardware encoder / decoder falls back to software. Encode lives in the shared core: NVENC
  (both OSes), AMF and Quick Sync (Windows), VAAPI for AMD / Intel (Linux), then a software encoder
  (SVT-AV1: royalty-free, real-time; no software H.264 encoder unless the owner asks, OpenH264 brings
  patent-licence strings). Decode in the native client: Vulkan Video on GPUI's device first (all three
  vendors on Linux), NVDEC and VAAPI as hardware fallbacks, D3D11VA on Windows, then dav1d / FFmpeg in
  software. The native client has no Chromium fallback, so a vendor path that silently fails is a
  missing feature there: probe, fall through in that order, and report which path is in use. Only
  NVIDIA hardware is on hand; AMD / Intel paths are compile- and unit-tested and listed for the owner.
  Encode is built (`docs/superpowers/specs/2026-11-26-encoders-every-vendor-design.md`): the probe
  test-encodes each backend, a stream start falls through them in order, `DECIBELL_ENCODER=nvenc|amf|qsv|
  vaapi|software` forces one, and `crates/decibell-core/tools/verify-encoders.md` is the one command per
  backend for hardware nobody here has. Software is offered only when no hardware encoder works at all,
  within CPU-count limits, and needs an FFmpeg with SVT-AV1 4.0+ (`tools/ffmpeg-encoders.md`; the Electron
  addon's has none and keeps its WebCodecs fallback). **Linux hardware encode is offered up to 4K at 120 fps**
  (owner, 2026-11-29; it was 4K60: `encoder_backend::hardware_ceiling` is a fixed ceiling, not a measurement, and
  both clients read it). The Linux capture still hands over CPU frames (PipeWire shared memory), so what holds
  depends on the picture's size: on an RTX 4080 1080p120 and 1440p120 do, 4K120 doesn't quite. Capturing without
  those copies (DMA-BUF straight to the encoder) is possible future work and **not to be attempted now** (owner:
  earlier attempts kept running into GPU driver problems).
- **Native client: four themes, Pure Black the default** (owner, 2026-11-30 and 2026-12-02): Pure Black, Pure Black
  (OLED), Nocturne, Matinee; IBM Plex Sans ("Decibell Plex") is bundled for the Pure Black pair. Graphite,
  Graphite Light and the three Console themes were removed from the native client: don't bring them back. The
  two Pure Black themes have no Electron counterpart, so captures beside Electron's exist only for Nocturne and
  Matinee.
- **Native-only voice features are the owner's own design** (2026-12-02; `docs/FEATURES.md` 7.12 to 7.17, 8.9,
  8.10): Music / Studio Mode (stereo Opus, speech processing bypassed), 2D spatial audio with a draggable stage,
  DeepFilterNet3 noise suppression beside RNNoise, the "You're muted" bubble, the clipping indicator,
  push-to-talk cues, the spoken voice privacy code, stream ducking, video error correction. There is no Electron
  behaviour to match for them; the audio rule above (a sample-exact test and the owner's listening test) applies
  to every one that changes what is heard.
- **Native client: the owner's answers of 2026-12-05** (the audit's 26 open decisions, each asked and answered;
  the full list with his words is `gpui-client/HANDOFF.md` §6 (a), and what of it is built is in `PARITY.md`).
  The ones a later session would otherwise undo or propose again:
  **Toasts** sit in the middle view (the chat / voice / home area, as in Discord), above an open dialog (that
  one then covers the first row of Settings or of a dialog for its 5 seconds is accepted for now: "We can change
  it later if needed"); an
  account notice such as "New sign-in to your account" is a dismissible banner like the crash-report notice,
  not a toast. **Never build or propose spellcheck or whole-interface zoom.** **Voice**: Opus DTX is off in
  normal voice (whatever passes the gate is coded as it is); Linux audio streams open at 48 kHz where the
  device offers it; a Studio Mode (stereo) sender follows the setting "Ignore spatial position for Studio Mode",
  on by default (heard unplaced and absent from the stage; off: folded to mono, then placed); the automatic gate
  is not retuned for knocks under Standard suppression (FEATURES says what gets through). **Streams**: the
  bitrate chosen in Go Live is the total sent, loss-recovery parity included; senders serve viewers' NACKs;
  4K at 120 fps stays offered with a note. **Pictures**: the 64 MP decode cap holds everywhere, the viewer
  included (he first chose a higher cap for the viewer and withdrew it the same day): a larger picture shows
  its thumbnail scaled up and says it is too large to show at full size, and Save writes the original file. **Kept on purpose**: a kick isn't a ban (a kicked member may rejoin
  a public community); the community accepts a role change on the owner; a Log Out that couldn't reach central
  leaves the device listed; the active tile's glow rests while the window is unfocused; the unwinding release
  profile and the malloc pin; the two Pure Black themes as they are; no patch for the drop target's swell; every
  recorded difference from Electron (`gpui-client/docs/electron-quirks.md`). **Publishing**: updates and
  downloads are to move to a website and server the owner owns, later ("I want to do the update system and
  publishing of the client on a website and server I own later"); until then only release candidates (GitHub
  pre-releases `native-<VER>-rc<N>`, never latest): no `native-v*` release, no AUR package for the native client,
  no code-signing certificate, Windows stays "Decibell Native" beside Electron, macOS not now. The project's
  licence is undecided and no native release goes out before it is; Sentry may be removed ("I might remove
  Sentry"): don't build more on it. **One wire change is allowed**: a `MEMBERSHIP_REMOVED` push from central to
  the account's other devices (the rule "no wire or server changes" in the native client's work is lifted for
  that change only; built 2026-12-05, a19).
- **Native client: dates, times and numbers follow the system's regional formats** (owner, 2026-11-26:
  "the date system is hardcoded to the US system; it should follow the system's setting"). The UI language
  stays English; the short-date order and separator, 12- / 24-hour time, the first day of the week and
  digit grouping come from the OS's format settings (Linux `LC_ALL` / `LC_TIME` / `LC_NUMERIC` / `LANG`,
  Windows' regional format), read once at startup by `decibell_model::regional`. Month and weekday names
  stay English, placed in the system's field order ("Saturday, 7 November 2026" for a day-first system).
  A `C` / `POSIX` time locale means "no preference", not glibc's US-ordered leftover (`%m/%d/%y`): it
  gets day-first dates with the month as a word ("7 Nov 2026", "Saturday, 7 November 2026"), 24-hour
  time, Monday first. That is Qt's C locale (what KDE shows), except that Qt's short date is the
  all-numeric "7 11 2026"; ours names the month so the order can't be misread. Settings → Appearance's time
  format still overrides 12 / 24 h. Never format a date, a time of day or a count by hand in
  `gpui-client/`. Electron formats by its UI language through `Intl` (Chromium ignores the OS's format
  setting) and isn't changed by this.
- **Native client on Windows: real implementations, compile-checked here, tested by the owner** (owner,
  2026-11-26). The native client is to replace Electron on Windows too. A session on Linux can't run
  Windows code, so every Windows side (stream video and D3D11VA decode, Go Live's source list, the desktop
  services) is written against the pinned sources, compiled by the Windows Native Check (which also runs
  whatever a GPU-less runner can run) and listed step by step in `gpui-client/docs/windows-owner-checks.md`.
  A Windows stub that reports "unsupported" is a missing feature, not a finished one; a parity row that
  only compiles on Windows is "needs owner", never "done". **The resource targets hold on Windows as on
  Linux** (owner, 2026-11-26: the native client ends with Electron's features and better memory, CPU,
  wakeups, startup and install size on both): Windows gets the same measurement harness
  (`tools/perf/windows/`), the Electron baseline is taken on the same Windows machine, and the owner runs
  both.
- **Native client: which output device plays what** (owner, 2026-11-26; Electron plays both of these on
  the OS default output). **Interface sounds** (join / leave, mute, the call ring) play on the voice output
  device chosen in Settings → Audio, in a voice session and outside one, never on the separate
  stream-output device. **Attachment playback** (video and audio attachments) follows the separate
  stream-output device when that option is on, like other people's stream audio, and the voice output
  device when it is off. Outside voice an interface sound opens a short-lived output stream and starts
  0.1–0.2 s late: accepted for now by the owner; don't keep a stream open at rest to shave it.
- **Native client: a DM is marked read only while it is being read** (owner, 2026-11-26: "That's how
  Discord does it"). A conversation's messages are marked read only while it is the open view, the window
  is focused **and** its list is scrolled to the bottom. A message that arrives otherwise stays unread (row
  badge, unread tile and, because read state syncs, on the account's other devices) until all three hold;
  then it is marked. Electron marks an open conversation read on every arrival whatever the focus or
  scroll position (`features/dm/DmChatPanel.tsx`) and isn't changed by this.
- **Electron client: prefer Chromium APIs over native Rust** for renderer-side jobs (Web Audio,
  `getDisplayMedia`, WebCodecs, `mediaDevices`, `<img>` / `<video>`) so the addon stays thin; keep native
  what holds sockets, speaks the wire, hooks the voice capture loop (AEC / AGC / NS) or owns files. The
  exception is measured need: hardware screen encode is native on Windows / Linux because WebCodecs
  can't reach NVENC on Linux and caps at 30 fps in this Electron build on Windows. (A GPUI client has
  no Chromium, so this doesn't carry over to it.)
- Attachment images are not cached across restarts, and nothing about a search is stored (owner).
- **Permissions v3** (`docs/superpowers/specs/2026-10-09-permissions-v3-design.md`): voice moves
  check only the mover (MOVE_MEMBERS in the target's channel + VIEW on the destination); a target
  who can't view / join it gets a runtime voice pass, by owner decision. "Members with this role
  can manage each other" covers nicknames + voice moderation only, never kick / ban / timeout /
  roles. Categories are plain groups unless "Channels follow this category's permissions" is on;
  only an explicit sync (incl. the Sync / Keep / Cancel prompt on dropping a channel into a syncing
  category) changes what a channel allows. Moves, switching sync off and deleting a category keep
  every channel's permissions.
- No per-user storage quota; only the free-space headroom check before accepting uploads.
- Backend identity is the **uid**, not the username, unless the username is the point. Owner rule
  (2026-10-14): every backend, central or community, keys stored rows, filters, ownership checks and
  purges on the account uid so a rename never breaks a feature; resolve names to uids at the request
  edge (e.g. `messages.sender_uid`). Flag username-keyed spots instead of leaving them. The migration
  is staged in `docs/superpowers/specs/2026-10-15-uid-identity-design.md` (all five stages done): every
  wire user reference carries `*_uid` next to the name, requests target by uid (community requests
  are uid-only; central takes a typed name only on DIRECT_MSG, friend ADD, call INVITE and key fetch),
  payload names are current names, and rows with an
  envelope also carry `sealed_*` names (what a v1 envelope binds). Never rewrite a stored sent-under
  name. Encryption binds the uid too: bundles (`binding` 2, existing ones rebound in place), uid
  fingerprints / safety numbers, DM envelopes `0x03`, channel envelopes `0x04`, call auth v2, MLS
  credentials `"<uid>"`, the keystore `e2ee/u<uid>.json` with uid-keyed pins. New envelopes
  are always v2; v1 (`0x01` / `0x02`) opens with the `sealed_*` names. Renames (Settings → Account):
  password-confirmed, two a day; the old name is reserved for the account for 14 days and still signs
  it in meanwhile. `USER_RENAMED {uid, username}` (no old name) goes to the account's watchers
  (presence subscribers) and its own other sessions, and
  `name_changes` rows are deleted once the 14-day reservation ends. **The renderer keys every user store on the uid**
  (owner, 2026-10-15): names come from `stores/usersStore.ts` (`useUserName(uid, fallback)` /
  `nameOf`), fed by `features/users/userDirectory.ts`, so a rename re-labels without moving state.
  People never see uids: the fallback is the payload's name, else "Unknown user". A community
  placeholder (negative uid) is drawn from its member row;
  legacy name claims end 2026-10-29 (`legacy_claims_until`: 14 days after renames shipped, when a
  newcomer could first hold the name). Central's names win in the users store; a community's only fill
  gaps (it learns renames late). A rename is only a database change: the fresh token reaches each
  community as `SESSION_TOKEN_UPDATE`, which renames the live session in place (no reconnect; the
  same packet carries the 6-hourly `TOKEN_REFRESH_REQ` renewal), and `members.name_iat` stops an older
  token from renaming a member back. The token keeps the name by owner decision (2026-10-15): a
  community has no user database, so central's signature on (uid, name) is how it learns a name it can
  trust. A uid-only token (Discord's design: one backend, one user table) would only move the rename
  path elsewhere. **The media plane names people by uid**: the relay stamps the
  decimal uid into `sender_id`, keyframe/NACK target `target_id` (a uid), streams are `<uid>_screen`,
  MLS credentials and per-sender media keys are the uid, P2P calls use both uids. Native media state
  keys on that string. A connection's UDP key stays the tail of the token it authenticated with
  (`CommunityClient::auth_jwt`).
- **Central is multi-threaded** (`docs/superpowers/specs/2026-10-15-central-scaling-design.md`):
  `DECIBELL_IO_THREADS` io threads with a strand per connection, handlers that query Postgres on a
  database pool (`DECIBELL_DB_THREADS`, default 64, capped to fit Postgres's `max_connections`: commits
  share disk flushes, which is what bounds the DM rate), bcrypt on a CPU pool (`DECIBELL_CPU_THREADS`);
  the session stops reading while a handler is away, so its packets stay in order. Postgres through
  `PgPool` (a lease per operation, never a connection per query). A handler that calls `run_blocking`
  must be listed in `Session::runs_on_strand`. A session touches only its
  own fields, on its strand; everything shared (connections, signed-in accounts with their devices and
  presence, the watch index, the call registry) lives in `SessionManager` behind its mutex, and
  `deliver_to_user` is the one way to reach an account (every device of it) — the seam a message bus
  replaces when central splits across machines. Deliveries
  and closes are posted to the target's strand; never call into a session (beyond `deliver`, which only
  posts) or the database while holding the directory's lock. Decided for later: DM attachments go to object storage as end-to-end encrypted
  blobs (central stores no file bytes), and message ids (DM and channel) promise only "64-bit and
  increasing over time" (room for Snowflake-style ids).
- **Central hardening** (`docs/superpowers/specs/2026-10-15-central-hardening-design.md`): a dropped
  connection signs back in with `LoginRequest.resume_token`, never the password (no bcrypt storm after a
  restart). Resume tokens are central-only by audience (`decibell_central_resume`): communities hold every
  member's session token, so a session token must never sign anyone into central, central refuses a token
  with an audience per packet, and communities refuse any token with an audience. They last 30 days from
  the password sign-in and a resume never extends them, and each is bound to its device and password sign-in
  (devices, below); `users.sessions_valid_after` cancels an account's older ones (a password change sets
  it). Limits live in `abuse_limits.hpp`: per address
  (connections, new connections, password sign-ins, sign-ups), failed sign-ins per account **and address**
  (owner decision: a griefer typing wrong passwords for someone's name holds only their own address) with
  an account-wide cap of 100, the
  server-wide connection cap from the open-file limit; per connection, DMs / reads / writes / sign-in
  attempts, status and presence changes, presence subscriptions, call signals and E2EE key requests are
  **paced** (an over-rate request waits, never dropped); renames and token renewals are refused with an
  answer. Tests bind a fresh loopback source
  address per connection. `src/server/tests/load.py` is the load test (results in the review log).
  The per-address limits key on the TCP peer: anything put in front of central (proxy, load balancer,
  TLS terminator) must pass the real client address (PROXY protocol v2), trusted only from the proxy.
- **Several devices per account** (`docs/superpowers/specs/2026-10-18-multi-device-design.md`, owner
  2026-10-18, review B3): all online together, as on Discord, never "last sign-in wins". Each install sends
  a random `LoginRequest.device_id` (native config); the same id replaces its own earlier connection
  (`SESSION_CLOSED {REPLACED}`: a live client reading it is a copied install and renews its id), other ids
  coexist up to 8 (a community's per-account session cap; above it devices would evict each other there),
  and over that the login is refused (`device_limit`), never by evicting a device. Presence is the
  account's: online until the last device leaves, Away only while every device idles. Whatever one device
  changes reaches the others: `OWN_PRESENCE` (status, message, friends-only DMs, idle), DM echoes / edits /
  deletes to every device, `DM_READ_SYNC`, friend lists, profile pushes to the account's other devices,
  `MEMBERSHIP_ADDED`, `MEMBERSHIP_REMOVED` (a membership that ends: by the community's revoke to every device of
  the account signed in at that moment, by a device's own clean-up to its other devices; a device not in a
  session with that community stops connecting to it and ignores a `MEMBERSHIP_ADDED` for it for 60 s, so a
  re-join within that minute shows on the other devices at their next sign-in). Calls ring every device of the callee; the first answer takes the call
  (`ANSWERED_ELSEWHERE` / `DECLINED_ELSEWHERE` to the rest), BUSY only when no device can ring, and the
  rest of the call stays between those two connections. A password sign-in needs a device id.
- **Devices and passwords** (`docs/superpowers/specs/2026-10-19-devices-and-password-design.md`, owner
  request 2026-10-19: sign out specific devices from a list, not only "all other devices", and change the
  password). A device is an install that signed in by password and wasn't signed out since: one `devices`
  row at central, and that row is what lets it back in without typing the password (resume tokens name the
  device and its password sign-in; a saved password signs in automatically, `LoginRequest.automatic`, only on
  a device the account has; typing always works). Signing a device out deletes the row, closes its
  connections (`SESSION_CLOSED {SIGNED_OUT}`: the client signs out and forgets its saved sign-in), refuses
  its resume / saved password with `LoginResponse.signed_out`, and reaches communities through their
  heartbeat (`ServerHeartbeatRes.revoked`: session tokens carry the device as `sid`; refused and closed for
  25 h, by when every token expired). Community sessions also end when their token expires unrenewed.
  Password change: confirmed with the current one (wrong ones count as failed sign-ins), signs out every
  other device (`PASSWORD_CHANGED`), keeps this one with a new resume token. The list shows the OS name
  (never the hostname), app version, address and activity; a typed sign-in on a new device notifies the
  account's other devices. Logging out tells central to forget the device. Installs from before devices are
  recorded at their next automatic sign-in for 30 days after migration 6; devices unused for 90 days are
  forgotten.
- UI snaps to the Design System v1 tokens (`electron-client/src/styles/globals.css`):
  no arbitrary px/shadows; radii via `rounded-*` so themes (e.g. console) can flatten them.
  Buttons copy the settings idiom: `rounded-sm bg-accent px-4 py-2 text-[13px] font-semibold text-on-accent hover:bg-accent-hover`.
  On/off switches are `components/Switch.tsx` — never hand-roll one (an absolutely positioned knob
  without an inset lands wherever the button centres content, i.e. off the track).
- Server nicknames render through `useDisplayName(serverId, uid, name)`; avatar colors hash the
  uid (stable across renames), the avatar letter is the current name's.
- The text channel header (`features/chat/ChannelHeader.tsx`: name, topic, members toggle, then the
  search box at the right end, 244 px centred over the 260 px members column — owner's order and
  placement) spans the chat **and** the right panel (members list / search results), which start under it, as in
  Discord (owner, 2026-10-14). MainLayout stacks it above both; it stays 48 px (h-12).
- Message list: `features/chat/RealMessageList.tsx` (real-DOM sliding window, both panels;
  no virtualization — react-virtuoso is gone, don't bring it back). Invariants: measure with
  `offsetTop`, never rects; the placement `useLayoutEffect` has no deps (runs every commit);
  `overflow-anchor` stays auto — Chromium anchors prepends (a programmatic `scrollTop` write
  cancels the wheel animation), the list's math is only the residual; trims cut by pixel
  distance on the side opposite the growth; rows keyed by message identity, never index.
  Design + postmortem: `docs/superpowers/specs/2026-08-25-real-dom-message-list-plan.md`.
- zustand selectors must return stable refs (`?? []`/`.filter` inside a selector loops);
  never combine two store hooks with `&&`.
- **Link previews are unfurled by the client**, in the Electron main process
  (`electron/main/linkPreview.ts`: OG/Twitter/`<title>` + oEmbed, image dimension probe,
  private-network guard, caps, cache) — not by either server. No proto/server work, works
  against every server version; the privacy trade is the Privacy-tab "Show link previews"
  toggle. Invite cards resolve against *our* central and ignore that toggle. Remote images
  are direct `<img src=https:>` (the CSP allows it); `http:` image refs are upgraded.
- **GIF search is KLIPY** (GIPHY supported) via `electron/main/gifs.ts` + `resources/gifs.json`.
  Google shut the Tenor API down on 2026-06-30 — never propose Tenor. Sending a GIF sends its
  https URL as the message text; the link preview renders it, and a message that is only a
  media link hides its URL text (`loneLink`). Content filter defaults to `low`; the
  Privacy-tab "Unfiltered GIF search" sends `off`.
- **Invite links are code-only**: `decibell://invite/<CODE>`; central resolves the code to
  host:port (+ name/description/picture for the card). Older `host:port/code` links still
  parse (`features/servers/inviteLink.ts` is the one grammar).
- **Sends are paced client-side** to the community's per-session message bucket
  (`features/chat/sendPacing.ts`: 10 burst / 2.7 per s mirror of the server's 10 / 3, reset on
  community auth, FIFO per server) — a burst is delayed, never dropped. The community paces every
  other request the way central does (`rate_bucket` / `hold_until_refill` in `src/community/main.cpp`,
  review B13): over a per-session bucket the request waits and the session stops reading, so order holds
  and nothing is dropped; a search is refused with `retry_after_ms` instead and stream thumbnails keep only
  the newest in a one-packet slot. The server answers a
  refused message with `CHANNEL_MSG_REJECTED {nonce}` so exactly that optimistic bubble is
  withdrawn; a 30 s echo watchdog is the backstop. Keep the client and server numbers in step.
  Optimistic bubbles render faded (`pending`) until the echo; DMs carry `DirectMessage.nonce`.
  Slowmode is mirrored the same way (`features/chat/slowmode.ts`): our echo starts the window, a
  refusal's `retry_after_seconds` corrects it, and the composer holds a send (text kept) and counts
  down instead of letting the server refuse it. Owner and Manage Messages in the channel bypass, as
  on the server. A refused send's text goes back in the message box.
- **DM calls are P2P over the native UDP engine**, wrapped in `MediaSocket` (`Plain` for the
  community relay — byte-identical; `Sealed` = AES-256-GCM + replay window, inner datagram
  unchanged). Central only relays `CALL_SIGNAL` (never persisted, INVITE gated by
  `check_dm_allowed`, per-session bucket) through a call registry: every device of the callee rings, the
  first answer takes the call, later signals stay between the two connections in it, and a signal for no
  call is dropped. STUN-only, no relay, IPv4; sealed sockets never
  `connect()` (peer learned from the last authenticated datagram); peer PINGs are reflected in
  `MediaSocket::recv`; `sender_id` = own uid (decimal). A call and a voice channel are mutually
  exclusive (one engine, one mic). `features/call/` + `native/src/commands/call.rs` +
  `crates/decibell-core/src/media/{media_socket,call_crypto,stun,punch}.rs`; design in
  `docs/superpowers/specs/2026-08-28-p2p-dm-calls-design.md`.
- **DM messages are end-to-end encrypted** when both users have set up encryption; plaintext
  otherwise, shown as such; a peer whose identity is pinned is never downgraded. Static
  X25519 identities (no forward secrecy — deliberate: history is server-fetched, there is no
  local message store), per-message HKDF + AES-256-GCM, passphrase (Argon2id) backup of the
  private keys on central, TOFU pins + safety numbers. Another device of the account gets the identity only
  from that backup (it reports locked; setup never publishes over a backup); a new identity on one device
  locks the others (`E2EE_KEYS_CHANGED`, or at their next bootstrap if they were away). **All crypto lives in native
  (`crates/decibell-core/src/e2ee/`)** — the renderer only ever sees decrypted events with `encrypted` /
  `decryptError`, and DM packets go through the ordered crypto worker (never decrypt inside
  `route_packets`: key fetches reply on that same loop). Central stores envelopes opaquely and
  gates the feature with `LoginResponse.e2ee_keys`. Design:
  `docs/superpowers/specs/2026-09-03-e2ee-dms-design.md`. **P2P calls sign their
  ephemeral keys with the same identity** and `call_connect` verifies before deriving media
  keys (fail closed when the peer has keys) — `2026-09-03-authenticated-p2p-calls-design.md`.
- **Community voice channels and streams are MLS-encrypted** (OpenMLS, one group per voice
  session, the community server is only the delivery service). Strict: no keys → no voice
  (renderer opens the passphrase prompt), plaintext media is ignored in a channel session, no
  fallback. Packet headers stay in the clear for the relay; payloads are sealed per sender per
  epoch (`media/frame_crypto.rs`), video at frame level so FEC/NACK are untouched. Stream
  thumbnails stay plaintext on purpose. Adding a media packet type? Add its sealed twin and
  teach the relay. Design: `2026-09-03-mls-voice-channel-encryption-design.md`.
- **Text channels encrypt per channel, default off** (owner decision: server-side search, when
  it ships, must keep working for people who never open settings). **Chosen at creation and fixed
  for the channel's life** (owner decision 2026-10-14, `ChannelCreateRequest.encrypted`). Switching
  an existing channel left mixed history. Switching off let an edit turn a sealed message into
  plaintext (erasing its attachment keys) and stopped key escrow for new members. Don't bring the
  switch back; a new channel is the workaround. The server still refuses a plaintext edit of a sealed
  row, for channels toggled before. Epoch keys escrowed to
  members as identity-sealed blobs on the community server (`e2ee/channel_keys.rs`), never MLS
  here (offline members, readable history, multi-device). The server enforces the wire format
  both ways. Channel names and topics stay in
  the clear, by owner decision (2026-10-14): they label the channel, not the conversation. The
  channel-settings topic field says so for encrypted channels. Design:
  `2026-09-04-encrypted-text-channels-design.md`.
- **User statuses are central's** (online / away / dnd / invisible; `users.presence_status`), shown
  to every signed-in user, **delivered by subscription**: a client watches the users it shows
  (`usePresence`, `useStatusMessage` and `UserAvatar` register interest; `features/presence/presenceInterest.ts`
  sends the set, native re-sends it after every login), and central sends `PRESENCE_DELTA` and the
  profile pushes (renames, avatars, E2EE keys) to watchers only, answering newly watched users with a
  `PRESENCE_UPDATE` (`covered_uids`, plus `avatars`: the picture of each one not visible, so offline people
  show theirs; an invisible user answers exactly like an offline one); there's no login snapshot. The
  client never watches itself: its own state comes from the login reply and `OWN_PRESENCE` (any device's
  change, its own echoed). The avatar
  cache (`stores/avatarStore.ts`) fetches 6 at a time, skips users scrolled away, and keeps at most 400
  loaded pictures of users off screen. An invisible user is absent, never
  "invisible" on the wire. Invisible is airtight by owner decision: every
  presence-revealing path asks `is_user_visible` (friend lists, call INVITE → PEER_OFFLINE), friends-only
  DMs are saved on the account so the DM gate answers the same online or not (clients adopt the account's
  value at sign-in instead of pushing their own), and clients tell each
  community `presence_hidden` / `PRESENCE_VISIBILITY` so rosters list them offline. Profile pushes are
  the exception (owner, 2026-10-15): renames, avatar changes and E2EE key changes are announced even
  while invisible, because clients need them; that they reveal activity is accepted. Statuses stay
  visible to every signed-in user, so rename notices aren't narrowed to friends either. Auto-away is a
  per-device idle flag (user threshold without input or speaking in voice, default 10 min, + lock/sleep), and the account shows Away only while
  every device is idle (our own dot follows `accountIdle`, as others see it); DND only silences the call ring /
  flash. A member list's Online / Offline sections follow the community's own view (connected there and
  not invisible), because the community pages and counts the roster by it (owner, 2026-10-18,
  `2026-10-18-roster-paging-design.md`); central's status sets the dot (away, DND) inside Online.
  Design: `docs/superpowers/specs/2026-10-11-user-status-design.md`. Custom status messages (emoji + 128
  chars, clear-after) ride the same presence entries, so others see them only while the user is visible;
  DM list rows keep the last-message preview instead (`2026-10-12-status-messages-design.md`).
- **Message search runs on the community server** (spec `2026-10-14-message-search-design.md`): an FTS5
  contentless-delete index kept by triggers (plaintext channels only), queried on a dedicated worker
  thread with its own read-only connection, never on the io thread. Every query walks an index in id
  order under a 3 s budget; counts stop at 10,000 or 250 ms ("N+"); one search per session, a new
  one supersedes. Owner decisions: encrypted channels get filters only (text never searched, skipped
  channels reported); senders match by uid; Discord-style UI (`features/search/`: header box + chips
  + results panel in the member list's place); a search covers every readable channel by default;
  below 1024 px the panel floats over the chat and Jump closes it; **no recent searches** — nothing
  about a search is stored on the device. The community server links its own pinned SQLite
  (`cmake/DecibellSQLite.cmake`, 3.53.4 amalgamation with FTS5, fetched by CMake): the index needs
  ≥ 3.43 and the Hetzner box's Debian 12 ships 3.40. Don't switch it back to the system library.
  The index stores the dotless ı as i (ı and i match each other, for Turkish; `search_index_version`
  2). "Inside words" (`match_within_words`, a chip/switch) is a bounded **scan** with the worker's
  `decibell_fold`, by measured choice: a trigram index cost +36–104% disk and ~25× per send.
- **Server-settings search runs on the community server** (owner decision): `MEMBER_SEARCH_REQ` for
  the Members tab / a role's holders / the add-members picker, `AuditLogRequest.query/actions` for the
  audit log, `RoleInfo.member_count` for role counts. Never filter only the loaded pages, and keep
  search results out of the roster store (`tabs/useMemberSearch.ts` owns them, patched by roster
  deltas). Unsaved role edits shake the save bar on a role switch; they're never silently dropped.
- **Channel settings** (`ChannelSettingsModal` + `features/servers/channelSettings/`) is the settings
  window with tabs, one draft and the RolesTab save bar. Owner decisions (2026-10-14): leaving with
  unsaved changes shakes the bar, never drops them; a channel's Permissions list only the overwrite
  bits for its type (categories keep all); delete and wipe use a plain `ConfirmModal`, no typed name.
- **Settings saves settle on the server's echo** (`features/servers/saveEcho.ts`, owner request
  2026-10-14): after Save the draft stays ("Saving…") until the store shows what was sent. A refusal
  or 5 s ends the wait and keeps the draft. Never clear a draft when the request goes out. Text
  fields clamp to the server's byte caps as typed (`lib/utf8.ts`), so a server-side clamp can't
  stop the echo from matching. Unsaved edits hold the window (owner, 2026-10-14): in Server Settings,
  Esc / ✕ / a backdrop click / a tab switch shake the open tab's `SaveBar` (`leaveGuard.ts`), as
  channel settings does on close.
- **Settings windows share one frame** (`components/SettingsWindow.tsx`: Settings, Server Settings,
  Channel Settings). Below 1024 px (`max-lg:`) the window goes nearly edge to edge and the sidebar
  folds into a 64 px icon rail; each icon shows its name on hover / focus. Owner decisions
  (2026-10-14): keep the app's 800×600 minimum window, switch at 1024 px, per-icon labels (no rail
  that slides open). Build new settings windows on this frame, not on a copy of it.
- **Attachments in encrypted channels are sealed client-side** (random key per file, 64 KiB
  AES-256-GCM chunks, sealed thumbnails; `features/chat/attachmentCrypto.ts` encrypts,
  `electron/main/attachmentCrypto.ts` + `attachmentFetch.ts` decrypt in the protocol / media
  server / netFetch paths — the two modules must stay byte-for-byte in step). Real metadata +
  key ride the message envelope (content tag 0x03, `EncryptedMessageBody`); the server keeps
  stand-ins + `attachments.encrypted` and binds only uploads whose flag matches the channel.
  The server still learns kind, ciphertext size and thumbnail sizes — accepted.

## Deeper docs

- `ARCHITECTURE.md` — the system reference: servers, tokens, the wire protocol per feature, encryption,
  the UDP media plane, the client's layers, and (§7.3) reusing the native crate in another client.
- `docs/FEATURES.md` — every user-visible feature, its rules, where it lives, and what isn't built.
- `electron-client/HANDOFF.md` — canonical Electron client hand-off: release history, gotchas (§5),
  building on Linux and Windows (§6), open items and pending live tests (§7). Read when resuming client work.
- `electron-client/PACKAGING.md` — packaging, CI, AUR.
- `gpui-client/HANDOFF.md` — the native GPUI client's hand-off: build, architecture, gotchas, measurements,
  what needs the owner; `gpui-client/PARITY.md` — its parity checklist; `gpui-client/docs/` — notes on
  the pinned GPUI and the video path.
- `tools/dev/README.md` — the local test stack (central + communities + seeded test accounts);
  `tools/perf/README.md` — the measurement harness.
- `docs/README.md` — index of the design records (`docs/superpowers/specs/`) and reviews.
- `src/community/tests/README.md`, `src/server/tests/README.md` — e2e harness usage.
- `docs/reviews/2026-08-23-community-server-review.md` — review findings + everything shipped since, with rationale.
