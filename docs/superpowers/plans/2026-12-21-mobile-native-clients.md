# Decibell Mobile Native Clients — Implementation Plan

Companion to `docs/superpowers/specs/2026-12-21-mobile-native-clients-design.md`. Designed to be executed step-by-step on the MacBook (which can build and test Rust, iOS via Xcode/Simulator/iPhone, and Android via Android Studio/NDK/Emulator/Pixel simultaneously), with server harnesses run in WSL2/Linux or Docker.

---

## Prerequisites — MacBook Toolchain Setup (Day 0)

Run once on the MacBook after cloning/pulling this branch:

1. **Xcode & iOS tools:**
   - Install Xcode 16+ from App Store, run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`, accept license, install iOS Simulator runtime.
   - Install `xcodegen` (`brew install xcodegen`) and `protobuf` (`brew install protobuf`) and `cmake` (`brew install cmake`).
2. **Rust targets & UniFFI / NDK tools:**
   ```sh
   rustup target add aarch64-apple-ios aarch64-apple-ios-sim aarch64-linux-android x86_64-linux-android
   cargo install cargo-ndk
   ```
3. **Android tools:**
   - Install Android Studio + Android SDK (API 35) + NDK r27+ (LTS) + CMake.
   - Export `ANDROID_HOME` and `ANDROID_NDK_HOME` in `~/.zshrc`.
4. **Branch setup:**
   - Cut branch `mobile-clients` from `gpui-client` (after verifying `git status` is clean).

---

## Phase 0 — Hoist Shared Pure-Rust Crates (Zero Behavior Change)

**Goal:** Move the UI-agnostic crates out of `gpui-client/crates/` into root `crates/` so both `gpui-client` and `mobile/` depend on one source of truth.

### Tasks
- [ ] **0.1** Audit imports in `decibell-attachments`, `decibell-unfurl`, `decibell-richtext`, `decibell-theme`, `decibell-highlight`, `decibell-tex` to confirm zero `gpui` dependencies.
- [ ] **0.2** Move those crates via `git mv gpui-client/crates/<name> crates/<name>`.
- [ ] **0.3** Update `[workspace]` members and `[workspace.dependencies]` paths in `gpui-client/Cargo.toml` (and any internal relative paths in `gpui-client/crates/*/Cargo.toml`, e.g. `decibell-model`).
- [ ] **0.4** Verify `gpui-client` builds and passes unit tests with zero regressions (`cd gpui-client && cargo test --lib -p decibell-theme -p decibell-richtext` and `cargo check --workspace` on Linux/Windows CI).

**Exit gate:** `gpui-client` compiles cleanly against the hoisted `crates/*`; commit as a standalone, clean refactor commit.

---

## Phase 1 — Make `decibell-core` Cross-Compile & Mobile-Ready

**Goal:** `crates/decibell-core` compiles cleanly for `aarch64-apple-ios`, `aarch64-apple-ios-sim`, `aarch64-linux-android`, and `x86_64-linux-android`, with mobile audio processing bypass and network suspend/resume hooks.

### Tasks
- [ ] **1.1 Cross-compile audit (`cargo check --target ...`):**
  - Run `cargo check --target aarch64-apple-ios --no-default-features` and `cargo ndk -t arm64-v8a check --no-default-features` inside `crates/decibell-core`.
  - Gate any remaining desktop-only modules/imports (`hotkeys`, `system_idle`, `remote_input`, `activity`, `media/capture_*`, `media/encoder_*`) cleanly behind `#[cfg(not(any(target_os = "ios", target_os = "android")))]` with clean no-op stubs where referenced by `api/*`.
  - Verify `audiopus` (`libopus` C build) cross-compiles with NEON enabled for both iOS SDK and Android NDK.
  - Verify `crates/vendor/cpal` compiles with CoreAudio on iOS and Oboe on Android (add `oboe` feature gate for `target_os = "android"` if needed).
  - Verify `if-addrs` on Android API 28–35 and iOS (gracefully handle empty interface lists if restricted).
- [ ] **1.2 Hardware Voice Processing Bypass (`crates/decibell-core/src/media/capture_chain.rs`):**
  - Introduce `AudioProcessingMode::{Software, OsHardwareVoice, Studio}` in `config.rs` / `capture_chain.rs`.
  - In `OsHardwareVoice`, skip `HighPass80`, `VoipAec3`, and software `RNNoise`/`DeepFilterNet3` while preserving input gain, soft peak limiter, `VoiceGate`, level metering, and Opus encoding.
  - Add sample-exact unit tests verifying `Software` mode is bit-identical to before and `OsHardwareVoice` cleanly bypasses AEC/NS with zero per-frame allocations.
- [ ] **1.3 Mobile Network Lifecycle Hooks (`crates/decibell-core/src/api/lifecycle.rs` & `net/`):**
  - Add `api::lifecycle::suspend_network()` (flush pending writes, stop reconnect timers, close Central + Community TCP connections if no voice/call is active; return `Suspended | KeptAliveForVoice`).
  - Add `api::lifecycle::resume_network()` (immediately trigger Central resume-token reconnect + community re-auth).
  - Add unit test verifying suspend drops socket tasks and resume reconnects cleanly.
- [ ] **1.4 Hardware Decode Caps Injection (`crates/decibell-core/src/media/caps.rs`):**
  - Allow mobile hosts to pass platform-probed hardware decode codecs (`H264`, `HEVC`, `AV1`) at `init()` or via `api::streaming::set_external_decode_caps(...)` so `JOIN_VOICE_REQ` advertises accurate mobile hardware capabilities.
- [ ] **1.5 Stateless Push-Decrypt Helper (`crates/decibell-core/src/e2ee/push_decrypt.rs`):**
  - Expose a minimal, allocation-light function that loads `<user_data_dir>/e2ee/u<uid>.json` read-only using `e2ee_local_key`, opens a single DM envelope (`envelope::open`) or cached channel key envelope (`channel_envelope::open`), zeroizes secrets, and returns `DecryptedPushPreview` or a typed fallback reason (`Locked`, `UnknownPeer`, `KeyChanged`, `Malformed`).
  - Ensure `keystore::save` always uses atomic write-to-temp-then-rename so a concurrent iOS NSE read never observes a partial file.
  - Add unit tests covering valid decrypt, wrong key, key-changed peer, and truncated file safety.

**Exit gate:** `crates/decibell-core` passes `cargo test --lib` on host AND builds cleanly for `aarch64-apple-ios`, `aarch64-apple-ios-sim`, and `aarch64-linux-android`.

---

## Phase 2 — Mobile Rust Workspace (`decibell-mobile-state`, `decibell-mobile-ffi`, Theme Gen)

**Goal:** Build the UI-agnostic state store, UniFFI bridge, XCFramework/Android `.so` build pipeline, and theme codegen.

### Tasks
- [ ] **2.1 Create `mobile/Cargo.toml`** (standalone workspace: `decibell-mobile-state`, `decibell-mobile-ffi`, `decibell-theme-gen`) with release profile (`opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "unwind"` — matching `gpui-client`'s unwind requirement for core's guarded media workers).
- [ ] **2.2 Build `mobile/crates/decibell-mobile-state`:**
  - Owns the Tokio runtime handle (small worker count, e.g. 2 threads on mobile), installs an `EventSink` into `decibell-core`, and maintains normalized uid-keyed state:
    - `AuthState` (session, uid, username, devices, E2EE lock/backup status, cert mismatch prompt)
    - `UsersMap` (uid → display name, avatar version, presence status, custom status)
    - `ServersState` (memberships, channels, categories, threads, roles, permissions, voice presence)
    - `MessagesState` (windowed message buffers per channel/DM, optimistic sends with nonce reconciliation, send pacing + slowmode mirror, read cursors, unread/mention counts, typing indicators)
    - `VoiceState` (connected channel / P2P call state, peers, speaking flags, spatial coordinates, watched streams, soundboard list)
    - `AttachmentsService` & `UnfurlService` (wrapping hoisted `decibell-attachments` and `decibell-unfurl`, using `decibell_core::net::tls::exact_connector`).
  - Coalesces rapid `CoreEvent` bursts (e.g. 16 ms / drain-channel batching) into per-slice change notifications so the UI wakes once per burst.
  - Unit tests driven by synthetic `CoreEvent` streams (optimistic echo, history prepend order, read-cursor sync, cert mismatch, rename propagation).
- [ ] **2.3 Build `mobile/crates/decibell-mobile-ffi` (UniFFI):**
  - Export `DecibellClient` object (init, shutdown, suspend/resume, all commands grouped cleanly, `set_observer(Box<dyn StateObserver>)`, `set_stream_frame_consumer(Box<dyn StreamFrameConsumer>)`).
  - Export top-level stateless `decrypt_push_payload(...)` (zero global state init; safe for iOS NSE's 24 MB ceiling).
  - Configure `uniffi-bindgen` generation for Swift and Kotlin.
- [ ] **2.4 Build `mobile/crates/decibell-theme-gen`:**
  - Generates `mobile/ios/Decibell/Theme/DecibellTheme.swift` and `mobile/android/app/src/main/java/com/decibell/app/theme/DecibellTheme.kt` from `crates/decibell-theme` (all 4 themes: Pure Black, Pure Black OLED, Nocturne, Matinee).
- [ ] **2.5 Build scripts:**
  - `mobile/scripts/build-ios.sh`: builds `aarch64-apple-ios` + `aarch64-apple-ios-sim`, packages `DecibellCore.xcframework`, generates Swift bindings into `mobile/ios/Decibell/Bridge/Generated/`.
  - `mobile/scripts/build-android.sh`: runs `cargo ndk -t arm64-v8a -t x86_64 -o mobile/android/app/src/main/jniLibs build`, generates Kotlin bindings into `mobile/android/app/src/main/java/com/decibell/app/bridge/generated/`.

**Exit gate:** Both `build-ios.sh` and `build-android.sh` succeed on the MacBook and produce linkable binaries + clean Swift/Kotlin bindings; `cargo test --workspace` passes in `mobile/`.

---

## Phase 3 — Push Notifications Backend (Proto + Central + Community)

**Goal:** End-to-end push notification infrastructure on Central and Community servers, fully tested before mobile UI integration.

### Tasks
- [ ] **3.1 Wire contract (`proto/messages.proto`):**
  - Add `PUSH_TOKEN_REGISTER_REQ = 239`, `PUSH_TOKEN_REGISTER_RES = 240`, `PUSH_TOKEN_UNREGISTER_REQ = 241`, `PUSH_TOKEN_UNREGISTER_RES = 242`, `COMMUNITY_PUSH_TRIGGER = 243` and their message definitions (`PushProvider`, `PushTokenRegisterRequest/Response`, `PushTokenUnregisterRequest/Response`, `CommunityPushTrigger`).
  - Add `api::push::{register_push_token, unregister_push_token}` in `crates/decibell-core` and update prost struct literals/matches.
- [ ] **3.2 Central DB Migration 9 (`src/server/auth_manager.{hpp,cpp}`):**
  - Bump `central_schema` from 8 → 9; create `device_push_tokens` (`device_row_id REFERENCES devices(id) ON DELETE CASCADE`) + `device_push_tokens_uid_idx`.
  - Add DB methods: `upsertPushToken`, `removePushToken`, `deleteInvalidPushToken`, `getPushTargetsForUids` (joining `devices`, `device_push_tokens`, `users.presence_status`, and `user_notification_settings`).
  - Add rate-limit bucket for `PUSH_TOKEN_REGISTER_REQ` in `src/server/abuse_limits.hpp`.
- [ ] **3.3 Central Push Dispatcher (`src/server/push_dispatcher.{hpp,cpp}`):**
  - Implement bounded async worker pool off the IO threads.
  - Implement **APNs HTTP/2** client (ES256 `.p8` JWT signing + caching, `alert` with `mutable-content: 1`, `voip` for PushKit, `background` for call cancel, `410`/`400` token cleanup).
  - Implement **FCM HTTP v1** client (Google service account RS256 OAuth2 token + caching, high-priority data-only messages, `UNREGISTERED` token cleanup).
  - Implement **UnifiedPush** HTTP POST client with private-IP SSRF guard (preventing malicious endpoint URLs from probing internal hosts).
  - Add a **mock push endpoint env var** (`DECIBELL_PUSH_TEST_SINK_URL` or loopback sink in test builds) so the Python e2e suite can assert exact dispatched payloads without hitting Apple/Google servers!
- [ ] **3.4 Wire Central triggers (`src/server/main.cpp`):**
  - `DIRECT_MSG` → enqueue push for recipient's eligible offline/backgrounded mobile devices (carrying sealed `envelope` if ≤ 2.8 KB).
  - `CALL_SIGNAL` (`INVITE`) → enqueue high-priority `APNS_VOIP` + FCM call wake; `CANCEL`/`ACCEPT`/`DECLINE` → enqueue silent `call_end` push.
  - `COMMUNITY_PUSH_TRIGGER` (verified via `DECIBELL_COMMUNITY_SECRET`) → filter by `user_notification_settings` + active sessions → enqueue pushes.
- [ ] **3.5 Community Push Forwarding (`src/community/`):**
  - On accepted `CHANNEL_MSG`, determine `mentioned_uids` (`@user` + reply target), `mentions_everyone`, `mentions_here`, `role_member_uids`, and (for small/medium communities or opted-in members) `all_member_uids`.
  - Forward `COMMUNITY_PUSH_TRIGGER` over the existing `central_sync` worker (non-blocking, never stalls the single `io_context` hot path). Set `preview_excerpt = ""` strictly whenever the channel is encrypted!
- [ ] **3.6 Server Verification Bar:**
  - Add Central migration test (`DECIBELL_E2E_SERVER_OLD` migrating schema 8 → 9).
  - Add Central e2e tests (`src/server/tests/e2e.py`): token register/unregister, cascade delete on device sign-out, DM push dispatch + suppression when muted/DND/active, `CALL_SIGNAL` VoIP push + cancel, `COMMUNITY_PUSH_TRIGGER` filtering for `LEVEL_ALL` / `LEVEL_MENTIONS` / `LEVEL_NOTHING` / `suppress_everyone` / `suppress_roles`, invalid token pruning.
  - Run Central under **ASan+UBSan** and **TSan** (`src/server/tests/README.md`) and verify `load.py` shows zero regression.
  - Add Community e2e tests (`src/community/tests/e2e.py`): plaintext vs encrypted channel trigger redaction, reply/mention extraction.

**Exit gate:** Both server suites, sanitizers, and `crates/decibell-core` tests pass with zero warnings/errors.

---

## Phase 4 — Mobile Apps MVP: Text, E2EE, Attachments & Theming (iOS + Android in Lockstep)

**Goal:** Ship a blazing-fast, visually polished text/DM/community client on both iOS and Android with full E2EE and attachments.

### Tasks
- [ ] **4.1 Project Scaffolding:**
  - **iOS:** Create `mobile/ios/project.yml` (XcodeGen) with two targets (`Decibell` app + `DecibellNSE` extension), shared App Group, Keychain Access Group, bundled `IBM Plex Sans` + `JetBrains Mono`, linked `DecibellCore.xcframework`.
  - **Android:** Create Gradle Kotlin/Compose project (`minSdk 28`, `targetSdk 35`, Compose BOM, Material3 edge-to-edge, bundled fonts, `jniLibs` + generated UniFFI Kotlin bindings).
- [ ] **4.2 Platform Core Services (Both OSes):**
  - Secure at-rest key manager (iOS Keychain Access Group / Android Keystore) generating/loading the 32-byte `e2ee_local_key` passed to `DecibellClient.init()`.
  - Lifecycle observer calling `suspend_network()` on background (when idle) and `resume_network()` on foreground.
  - `CERT_MISMATCH` modal sheet displaying SHA-256 fingerprint + explicit trust/cancel action.
- [ ] **4.3 Auth, E2EE Bootstrap & Theme Shell:**
  - Sign-in / Register / Auto-resume screen (Pure Black default, OLED-ready).
  - E2EE passphrase unlock / backup creation / recovery flow.
  - Settings → Appearance (switch live between Pure Black, Pure Black OLED, Nocturne, Matinee; 12/24h time override; text scale) + Devices list & remote sign-out.
- [ ] **4.4 Adaptive Navigation & Community/Channel Browsing:**
  - Bottom tab shell (`Servers`, `DMs`, `Mentions`, `You`) + 120Hz swipe drawer (`Server rail + Channels` ↔ `Active Chat` ↔ `Members / Pinned / Search`) + tablet split view.
  - Categories, text/voice/forum channels, threads, unread/mention badges, server/channel mute controls (wired to `NOTIFICATION_SETTINGS_SET_REQ`), invite resolution & joining.
- [ ] **4.5 High-Performance Message List & Composer:**
  - **iOS:** Inverted/bottom-anchored high-performance `UICollectionView` (wrapped cleanly in SwiftUI) or `LazyVStack` benchmarked to 120Hz with 0 px prepend anchor stability on 10k messages.
  - **Android:** `LazyColumn(reverseLayout = true)` with stable keys (`messageId` / `nonce`), 0 px prepend anchor, minimal recomposition scopes.
  - Rich-text renderer driven by `decibell-richtext` + `decibell-highlight` + `decibell-tex` spans (Markdown, code blocks with copy button, inline TeX, emoji, autolinks, mentions, invite cards).
  - Optimistic send bubbles, slowmode countdown, reply bar, edit/delete, reaction bar + haptic picker, typing indicator, read-marking rule (only when open + foregrounded + at bottom).
- [ ] **4.6 Attachments, Lightbox, Link Previews & Search:**
  - Photo/Video/File picker (`PhotosPicker` / Android Photo Picker) → native thumbnail + ThumbHash + metadata probe (no FFmpeg) → `decibell-attachments` chunked encrypted upload with progress.
  - In-memory byte-bounded image cache (never persisted across restarts), 64 MP decode cap, full-screen pinch-to-zoom lightbox + native Save/Share sheet.
  - Link preview cards (from `decibell-unfurl`), GIF picker, and in-community message search (never persisted).

**Exit gate:** Both apps run end-to-end against `tools/dev/local-stack.sh` on real iPhone + real Android phone; send/receive E2EE DMs, encrypted channel messages, encrypted attachments, reactions, and threads seamlessly alongside `gpui-client`.

---

## Phase 5 — Voice, P2P Calls, Hardware Stream Viewing & Push Client Wiring

**Goal:** Complete V1 by adding real-time voice/calls, hardware-decoded stream viewing, and live push notifications on both platforms.

### Tasks
- [ ] **5.1 Push Notifications Client Wiring:**
  - **iOS:**
    - Request `UNUserNotificationCenter` permission, register APNs token (`PUSH_TOKEN_APNS`) and PushKit VoIP token (`PUSH_TOKEN_APNS_VOIP`) via `register_push_token`.
    - Implement `DecibellNSE`: read `e2ee_local_key` from shared Keychain, call `decrypt_push_payload()`, format grouped `INSendMessageIntent` communication notifications with sender avatar. Verify NSE peak RAM ≤ 12 MB in Instruments.
    - Deep-link tap routing: tapping a notification opens directly into that DM or server channel.
  - **Android:**
    - Implement `DecibellPushService` (FCM HTTP v1 + optional UnifiedPush receiver), register token via `register_push_token`.
    - Decrypt E2EE payloads via `decrypt_push_payload()`, render `MessagingStyle` notifications with conversation shortcuts, Direct Reply, and Mark as Read actions.
    - Deep-link intent routing into target DM or channel.
- [ ] **5.2 Mobile Voice & OS Audio Integration:**
  - **iOS:** `AVAudioSession` manager (`.voiceChat` for speech / `.measurement` for Studio Mode, route picker via `AVRoutePickerView`, interruption & route-change observers), `CallKit` (`CXProvider` + `CXCallController`) for both P2P DM calls and background voice keep-alive, Live Activity / Dynamic Island active-voice pill.
  - **Android:** `DecibellVoiceService` (`ForegroundService` with microphone + mediaPlayback / phoneCall types), `AudioManager` communication routing (earpiece / speaker / Bluetooth SCO & BLE Audio), `Telecom` / `CallStyle` incoming call notifications.
  - **Shared UI:** Persistent floating voice pill, expandable Voice Stage sheet, speaking indicators, Mute / Deafen / VAD / PTT toggle, per-peer volume, Soundboard drawer, draggable **2D Spatial Audio Stage**, P2P call ringing/accept/decline/hangup UI.
  - **Verification:** Two-person listening test (iPhone ↔ desktop, Android ↔ desktop, iPhone ↔ Android) verifying zero popping, clean AEC on speakerphone, clean Bluetooth switching, and background call survival with screen locked.
- [ ] **5.3 Hardware Stream Viewing (`VideoToolbox` & `MediaCodec`):**
  - Advertise hardware decode caps (`VTIsHardwareDecodeSupported` / `MediaCodecList`) to `decibell-core`.
  - **iOS:** `VideoToolboxDecoder` + `AVSampleBufferDisplayLayer` + `AVPictureInPictureController` + fullscreen landscape viewer with pinch-to-zoom and stream volume/ducking controls.
  - **Android:** Async `MediaCodec` bound to `AndroidExternalSurface` + Android PiP + fullscreen landscape viewer with pinch-to-zoom.
  - **Verification:** Watch 1080p60 and 1440p60 desktop streams (H.264, HEVC, and AV1 on supported chips) on real devices; confirm 0 CPU frame copies, clean recovery from forced packet loss (`media-impair`), and smooth PiP while browsing chat.

**Exit gate:** Full V1 feature set verified end-to-end on real iOS + Android hardware, including cold-killed-app push notifications for E2EE DMs, mentions, and incoming calls.

---

## Phase 6 — Resource Audit, Hardening & Distribution Prep

**Goal:** Measure every target in Spec §2, fix any regressions, and prepare TestFlight + Android distribution.

### Tasks
- [ ] **6.1 Automated & Manual Performance Audit:**
  - **iOS (Xcode Instruments):** Measure cold start, idle private RAM, idle CPU/wakeups, NSE peak RAM, 10k-message 120Hz scroll frame times, 1080p60 stream decode energy/CPU, IPA size.
  - **Android (Macrobenchmark + Profiler):** Measure cold start, `dumpsys meminfo` PSS/private dirty, 120Hz scroll jank (`FrameTimingMetric`), stream decode CPU/battery, arm64 AAB/APK size.
  - Record numbers in `mobile/PERF.md` (mirroring desktop's `tools/perf/results/`).
- [ ] **6.2 Edge-Case & Resilience Testing:**
  - Network switches (Wi-Fi ↔ 5G) mid-voice call and mid-chat scroll.
  - App killed in background → incoming E2EE DM push → tap → decrypt → instant conversation load.
  - App locked in pocket → incoming P2P call → PushKit/CallKit & Android CallStyle wake → answer → sealed UDP hole punch succeeds.
  - Multi-device sign-out from desktop → mobile immediately receives `SESSION_CLOSED`, wipes credentials, and stops receiving pushes.
- [ ] **6.3 Distribution & CI:**
  - GitHub Actions workflow (`mobile-check.yml`): Rust cross-compile checks, `mobile/` unit tests, iOS Simulator build + test on `macos-latest`, Android debug build + unit tests on `ubuntu-latest`.
  - Release signing setup: iOS TestFlight (App Store Connect + APNs `.p8` production key) and Android signed APK/AAB (Play Store internal track + self-hosted APK option matching owner's future website distribution plan).

**Exit gate:** Every metric in Spec §2 meets target on real hardware; ready for TestFlight & Android beta rollout.
