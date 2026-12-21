# Decibell Mobile Native Clients (iOS & Android)

2026-12-21. **Owner decision: Decibell Mobile is built natively per platform — SwiftUI on iOS and Jetpack Compose on Android — over the shared Rust core (`crates/decibell-core`) bridged with UniFFI.** Push notifications (DMs, mentions/replies, and incoming calls) are in scope for V1 alongside text, E2EE, voice, P2P calls, and hardware-decoded stream viewing.

The targets are identical to the desktop GPUI migration (`2026-11-26-gpui-native-client-design.md`): **blazing-fast, lightweight, optimized, lean, modern, and visually eye-pleasing.** Every layer choice below is judged by measurable runtime budgets (cold start, idle RAM, 120Hz frame pacing, battery wakeups, install size) and audio/video quality.

Companion documents:
- Implementation plan: `docs/superpowers/plans/2026-12-21-mobile-native-clients.md`
- System architecture: `ARCHITECTURE.md`
- Desktop native design & standing rules: `CLAUDE.md`, `docs/superpowers/specs/2026-11-26-gpui-native-client-design.md`

---

## 1. Architecture Decision & Scope

### 1.1 Why Native UI + Shared Rust (UniFFI)

Because Decibell already keeps its protocol, networking, TLS cert pinning, E2EE (X25519/Ed25519/OpenMLS), voice DSP/Opus/UDP engine, attachments crypto, link unfurling, rich-text parser, and design tokens in UI-agnostic Rust crates, cross-platform UI frameworks do not save business logic — they only add a runtime/engine overhead and friction around mobile VoIP and media APIs.

- **Zero extra runtime/VM:** No Dart VM, no Impeller/Skia bundle, no Hermes/JS runtime, no WebView.
- **First-class OS & media plumbing:** Direct Swift/Kotlin access to `CallKit`, `PushKit`, `AVAudioSession`, `VideoToolbox`, `Metal`, `NotificationServiceExtension`, Android `Telecom`/`ForegroundService`, `AAudio`/`Oboe`, `MediaCodec`, `SurfaceView`, Keychain, and Android Keystore.
- **Shared state & zero drift:** A UI-agnostic Rust state layer (`decibell-mobile-state`) turns `decibell-core`'s 85 `CoreEvent` variants into coalesced, immutable snapshots/diffs exposed through **UniFFI**, keeping both SwiftUI and Jetpack Compose thin, declarative, and behaviorally identical.

### 1.2 V1 Scope

**Included in V1:**
- **Accounts & security:** Sign-in, resume tokens, multi-device list & remote sign-out, password change, TLS certificate pinning (`CERT_MISMATCH` interactive trust flow), Keychain/Keystore-protected E2EE local key, passphrase backup & restore, peer identity pin/change alerts.
- **Communities & text:** Server list, categories, text/voice/forum channels, threads, real-time messaging, optimistic sends + slowmode/rate pacing, replies, edits, deletes, reactions, typing indicators, unread/mention badges + cross-device read sync (`CHANNEL_READ_SYNC`, `DM_READ_SYNC`), message search, rich text (Markdown subset, syntax-highlighted code blocks, inline TeX/KaTeX rendering, custom/Unicode emoji, autolinks, invite cards), link previews, GIF search (KLIPY/GIPHY).
- **Attachments:** Chunked AES-256-GCM encrypted & plaintext uploads (camera/photo library/files, thumbnail + ThumbHash generation), progressive downloads, inline image viewer (respecting the 64 MP decode cap), inline audio/video playback, native Share Sheet export.
- **Direct Messages & Friends:** Friends list, requests, presence & custom status messages, E2EE DMs, DM reactions, DM privacy toggle.
- **Voice & P2P Calls:** Community voice channels (strict MLS E2EE), P2P sealed DM calls (STUN + hole punch), mute/deafen, VAD + Push-to-Talk, speaking indicators, voice presence, earpiece / speaker / Bluetooth routing, soundboard playback, 2D spatial audio stage, Studio Mode, CallKit (iOS) and ForegroundService / Telecom (Android).
- **Stream Viewing:** Watch community and P2P screen streams with 100% hardware video decode (`VideoToolbox` / `MediaCodec`), landscape fullscreen + pinch-to-zoom + Picture-in-Picture (PiP), stream audio + stream ducking, stream thumbnails.
- **Push Notifications (V1):** Zero-knowledge push notifications for E2EE DMs, encrypted/plaintext community mentions & replies, and incoming DM calls via APNs + PushKit (iOS), FCM HTTP v1 (Android), and optional UnifiedPush (de-Googled Android). Respects Central's synced `user_notification_settings`.
- **Theming & Appearance:** All four Decibell themes — **Pure Black** (default), **Pure Black (OLED)**, **Nocturne**, **Matinee** — generated directly from `decibell-theme`, bundled `IBM Plex Sans` + `JetBrains Mono`, system regional date/time/number formatting.

**Deferred post-V1 (V1.1+):**
- Mobile screen broadcasting (`ReplayKit` Broadcast Upload Extension / Android `MediaProjection`).
- Full community administration suite (role permission matrix, category sync matrix, audit log, storage headroom config). V1 includes basic moderation (kick, ban, timeout, nickname, voice mute/deafen/move/disconnect, invite creation/sharing).
- Remote game takeover, desktop plugins/overlays, desktop global hotkeys.

---

## 2. Performance & Resource Targets

Measured on real hardware — **iOS** (Xcode Instruments: Allocations, Time Profiler, Core Animation FPS, Energy Log) on a modern iPhone, and **Android** (Android Profiler + Macrobenchmark + `dumpsys meminfo`) on a mid-range ARM64 device — against the local stack (`tools/dev/local-stack.sh`).

| Metric | iOS Target | Android Target |
|---|---|---|
| Cold start to interactive chat (warm cache / resume token) | ≤ 350 ms | ≤ 450 ms |
| Idle foreground private memory (busy channel open) | ≤ 60 MB | ≤ 85 MB |
| iOS Notification Service Extension peak memory | ≤ 12 MB (hard OS ceiling: 24 MB) | N/A |
| Idle foreground CPU | ≤ 0.5% (0 timers other than 30 s server pings) | ≤ 0.5% |
| Idle frames rendered | 0 frames/s while screen is static | 0 frames/s |
| Background sockets & wakeups (not in voice/call) | 0 open sockets, 0 wakeups (push-driven) | 0 open sockets, 0 wakeups |
| Install / download size (arm64 release) | ≤ 20 MB IPA | ≤ 22 MB per-ABI AAB |
| Scrolling a 10k-message channel | Locked 120Hz (≤ 8.3 ms/frame), 0 px jump on prepend | Locked 120Hz (≤ 8.3 ms/frame), 0 px jump on prepend |
| Stream viewing (1080p60 / 1440p60) | 100% HW decode (`VideoToolbox`), 0 CPU frame copies | 100% HW decode (`MediaCodec`), 0 CPU frame copies |

**Rules of the code (carried over from `CLAUDE.md`):**
1. **No polling timers.** Timers exist only for live reasons (slowmode countdown, 45 s call ring, typing expiry, toast lifetime) and stop when the reason ends.
2. **One UI wake per burst of core events.** `decibell-mobile-state` coalesces bursts off the main thread and delivers per-slice diffs so typing or a message in a background channel never invalidates an unrelated screen.
3. **No per-frame allocation on hot paths** (scroll layout, audio callbacks, video frame handoff).
4. **Audio and video quality outrank battery/CPU savings in the live media path.** Never pause or restart audio streams to save wakeups; any change that alters audible output requires a sample-exact test and the owner's two-person listening test.
5. **Standing privacy/data rules hold unchanged:** uid identity everywhere, no attachment image cache persisted across app restarts, no search history persisted, DMs marked read only while open + foregrounded + scrolled to bottom, no FFmpeg bundled on mobile.

---

## 3. Repository & Crate Layout

Decibell intentionally keeps **no root Cargo workspace** (so each client owns its own `Cargo.lock` and `target/`). We preserve that rule and hoist the four UI-agnostic crates out of `gpui-client/crates/` into root `crates/` so desktop and mobile share them cleanly without cross-client path tangles.

```
crates/
  decibell-core/             Existing shared core (networking, protocol, E2EE, voice, UDP)
  decibell-attachments/      Hoisted from gpui-client/crates/ (plain Rust; `media-probe` OFF on mobile)
  decibell-unfurl/           Hoisted from gpui-client/crates/ (plain Rust link previews + SSRF guard + GIFs)
  decibell-richtext/         Hoisted from gpui-client/crates/ (plain Rust grammar, emoji, autolinks)
  decibell-theme/            Hoisted from gpui-client/crates/ (zero-dep design tokens for all 4 themes)
  decibell-highlight/        Hoisted from gpui-client/crates/ (syntax highlighting spans, pure data)
  decibell-tex/              Hoisted from gpui-client/crates/ (TeX parser, pure data)
  vendor/cpal/               Existing patched cpal

mobile/
  Cargo.toml                 Mobile Rust workspace (own Cargo.lock, own target/)
  crates/
    decibell-mobile-state/   UI-agnostic client stores, event coalescer, send pacing, read-sync logic
    decibell-mobile-ffi/     Thin UniFFI crate (`staticlib` for iOS, `cdylib` for Android) + NSE crypto helper
    decibell-theme-gen/      Build tool generating DecibellTheme.swift and DecibellTheme.kt from decibell-theme
  scripts/
    build-ios.sh             Builds aarch64-apple-ios + aarch64-apple-ios-sim → DecibellCore.xcframework + Swift bindings
    build-android.sh         cargo-ndk build (arm64-v8a + x86_64) → jniLibs + Kotlin bindings
  ios/
    project.yml              XcodeGen spec (deterministic, merge-friendly .xcodeproj generation)
    Decibell/                SwiftUI app target (iOS 17.0+)
      App/                   App entry, lifecycle, deep links, APNs/PushKit delegates
      Bridge/                Generated UniFFI Swift + Observable state adapters + VideoToolbox decoder
      Theme/                 Generated DecibellTheme.swift + bundled fonts
      Features/              Auth, Servers, Channels, Chat, DMs, Friends, Voice, StreamPlayer, Settings, Search
    DecibellNSE/             iOS Notification Service Extension (stateless Rust E2EE decrypt, <12 MB RAM)
  android/
    settings.gradle.kts      Android Gradle project (minSdk 28, targetSdk 35)
    app/src/main/java/com/decibell/app/
      bridge/                Generated UniFFI Kotlin + StateFlow adapters + MediaCodec decoder
      theme/                 Generated DecibellTheme.kt + bundled fonts
      service/               DecibellVoiceService (ForegroundService), DecibellPushService (FCM + UnifiedPush)
      ui/                    Jetpack Compose screens matching iOS feature parity
```

### 3.1 The UniFFI Boundary (`decibell-mobile-ffi`)

1. **Commands:** Thin async UniFFI methods delegating to `decibell-mobile-state` / `decibell_core::api::*`. Return typed `MobileError` (preserving `CoreError`'s `ErrorKind` + message).
2. **State observation:** One `StateObserver` UniFFI callback interface with granular topic callbacks (`on_auth_changed`, `on_servers_changed`, `on_channels_changed(server_id)`, `on_messages_changed(conversation_key)`, `on_voice_changed`, `on_presence_changed`, `on_toast`, etc.). Each callback passes a compact UniFFI record/delta, and the Swift (`@Observable`) / Kotlin (`MutableStateFlow`) wrapper hops to the main actor/dispatcher once per burst.
3. **Zero-copy-style video frame handoff:** `StreamFrameConsumer` UniFFI callback passes `(stream_key, codec, timestamp_us, is_keyframe, discontinuity, data: Vec<u8>)` directly on the receive/handoff thread (never the main UI thread!) into `VTDecompressionSession` / `MediaCodec`.
4. **Stateless push-decrypt entrypoint (critical for iOS NSE):**
   ```rust
   #[uniffi::export]
   pub fn decrypt_push_payload(
       user_data_dir: String,
       e2ee_local_key_b64: String,
       account_uid: i64,
       payload: PushDecryptRequest,
   ) -> PushDecryptResult
   ```
   Opens `<user_data_dir>/e2ee/u<uid>.json` (and cached channel epoch keys if present) directly using `decibell_core::e2ee::keystore`, decrypts the single envelope in place, zeroizes key material, and returns immediately — **no Tokio runtime, no `AppState`, no `cpal`, peak memory < 4 MB**.

---

## 4. Adapting `decibell-core` for Mobile

### 4.1 Cross-Compilation & Dependency Audit

Desktop-only dependencies (`ffmpeg-next`, `pipewire`, `zbus`, `x11rb`, `wayland-client`, `windows`, `khronos-egl`, `gl`, `libloading`) are already gated to `target_os = "linux"` or `target_os = "windows"`. On `target_os = "ios"` and `target_os = "android"`:

| Crate | Mobile Strategy |
|---|---|
| `tokio`, `tokio-rustls`, `rustls`, `ring` | Compiles cleanly for iOS & Android arm64. |
| `prost`, `openmls`, `x25519-dalek`, `ed25519-dalek`, `argon2`, `aes-gcm` | Pure Rust; compiles cleanly. |
| `audiopus` (`audiopus_sys`) | Cross-compile bundled `libopus` C library via CMake (`CMAKE_TOOLCHAIN_FILE` from Android NDK / iOS SDK). Verify NEON SIMD flags (`-DOPUS_ENABLE_NEON=ON`). |
| `cpal` (`crates/vendor/cpal`) | Uses CoreAudio on iOS and Oboe (AAudio + OpenSL ES fallback) on Android (`cpal` feature `oboe-shared-stdcxx` or static `libc++_static` — verify vendored patch compatibility). |
| `aec3`, `nnnoiseless` (RNNoise) | Pure Rust; compiles cleanly. |
| `dfn3_rs` (DeepFilterNet3) | Pure Rust SIMD; benchmark CPU & battery draw on mobile arm64. Default mobile noise suppression to OS Hardware NS (or RNNoise); keep DeepFilterNet3 available as an opt-in "Enhanced" toggle with a battery note. |
| `if-addrs` | Verify iOS/Android permissions & interface enumeration for P2P host candidates (Android 11+ restricts `netlink` MAC enumeration; verify `getifaddrs` works cleanly on API 28–35). |
| `decibell-attachments` | Build with `default-features = false` (no `media-probe` / no FFmpeg). Mobile reads video dimensions/duration/poster via native `AVAssetImageGenerator` (iOS) and `MediaMetadataRetriever` (Android). |

### 4.2 Mobile Audio Pipeline & Hardware Voice Processing

Desktop runs software `HighPass80 → WebRTC AEC3 → RNNoise/DFNet3 → VoiceAgc → SoftPeakLimiter → VoiceGate → Opus`. On phones, speakers sit centimeters from the microphone with nonlinear enclosure acoustics where the OS's calibrated hardware DSP dramatically outperforms generic software AEC.

We add an explicit mode in `crates/decibell-core/src/media/capture_chain.rs`:
- **`AudioProcessingMode::Software`** (desktop default): Full Rust DSP chain unchanged.
- **`AudioProcessingMode::OsHardwareVoice`** (mobile default for speech):
  - **iOS:** Native layer configures `AVAudioSession` (`.playAndRecord`, mode `.voiceChat`, `.allowBluetooth`, `.allowBluetoothA2DP`, preferred 48 kHz / 20 ms IO buffer) and runs Apple's hardware `VoiceProcessingIO` (or CoreAudio with VPIO) which provides calibrated AEC + NS + AGC. Rust's `capture_chain` bypasses `HighPass80`, `VoipAec3`, and software `RNNoise`, keeping the soft peak limiter, `VoiceGate` (VAD/PTT), level metering, and Opus encoder.
  - **Android:** Native layer sets `AudioManager.MODE_IN_COMMUNICATION`, requests `AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE`, manages Bluetooth SCO / BLE Audio / speakerphone routing via `AudioManager.setCommunicationDevice` (API 31+, fallback on 28–30), and opens `Oboe` with `Usage::VoiceCommunication` + `InputPreset::VoiceCommunication` (enabling the SoC's hardware AEC/NS). Rust's `capture_chain` uses `OsHardwareVoice`.
- **`AudioProcessingMode::Studio`** (Studio Mode / Music Mode on mobile): Switches iOS to `.measurement` / Android to `InputPreset::Unprocessed`, disables OS voice processing, and runs raw stereo Opus just like desktop.

**Audio route & interruption handling:**
- Handle iOS `AVAudioSession.interruptionNotification` (cellular phone call interrupts voice → mute/suspend cleanly, resume on `.shouldResume`) and `routeChangeNotification` (AirPods plugged/unplugged → seamless device rebind without popping).
- Handle Android `AudioManager.OnAudioFocusChangeListener` and `ACTION_SCO_AUDIO_STATE_UPDATED` / `AudioDeviceCallback`.

### 4.3 Mobile Network Lifecycle (Suspend / Resume)

Mobile OSes suspend backgrounded processes within ~20–30 s and terminate apps holding locked files in shared containers (`0xdead10cc` on iOS).
Add two explicit lifecycle commands in `crates/decibell-core/src/api/lifecycle.rs`:
- **`suspend_network()`:** Called when app enters background **and** no voice session or P2P call is active. Flushes pending read cursors/config writes, cancels reconnect timers, cleanly closes Central and Community TLS sockets, and pauses the Tokio timer wheel. Zero background CPU or wakeups; Push Notifications take over.
- **`resume_network()`:** Called on app foreground (or push-initiated VoIP wake). Immediately reconnects Central with the 30-day `resume_token` (no password/bcrypt cost), reconnects active memberships, and fetches missed message deltas. Target time to live state: ≤ 300 ms on warm LTE/Wi-Fi.

---

## 5. Push Notifications Architecture (V1)

### 5.1 Goals & Security Invariants

1. **Zero-knowledge for E2EE:** Central and Apple/Google push relays **never** see plaintext of E2EE DMs or encrypted text channels.
2. **Self-hoster friendly:** Community server operators **never** configure Apple `.p8` keys or Firebase credentials. Communities forward push triggers to Central over the existing authenticated community↔central TLS channel (`DECIBELL_COMMUNITY_SECRET`).
3. **Unified preferences:** Central evaluates `user_notification_settings` (existing migration 7) server-side before dispatching, so muted servers/channels/DMs and `@everyone`/role suppressions work identically across desktop and mobile without waking the phone.
4. **No leaked pushes after sign-out:** Push tokens are foreign-keyed to `devices(id) ON DELETE CASCADE`, so remote sign-out or password change immediately stops all pushes to that device.

### 5.2 Wire Protocol Additions (`proto/messages.proto`)

Next free `Packet.Type` and `oneof payload` numbers start at **239** (immediately after `SOUNDBOARD_PLAY_REJECTED = 238`):

| Type & Field # | Direction | Auth | Purpose |
|---|---|---|---|
| `PUSH_TOKEN_REGISTER_REQ = 239` | client → central | Session JWT | Registers or updates a push token for the current device (`sid` from JWT). |
| `PUSH_TOKEN_REGISTER_RES = 240` | central → client | — | `{ bool success, string message }` |
| `PUSH_TOKEN_UNREGISTER_REQ = 241` | client → central | Session JWT | Removes push token(s) for this device (explicit logout / push disabled). |
| `PUSH_TOKEN_UNREGISTER_RES = 242` | central → client | — | `{ bool success, string message }` |
| `COMMUNITY_PUSH_TRIGGER = 243` | community → central | `DECIBELL_COMMUNITY_SECRET` | Requests Central to push eligible offline/backgrounded mobile devices for a channel message / mention / reply. |

```protobuf
enum PushProvider {
  PUSH_PROVIDER_UNSPECIFIED  = 0;
  PUSH_PROVIDER_APNS         = 1; // iOS alert / mutable-content push
  PUSH_PROVIDER_APNS_VOIP    = 2; // iOS PushKit VoIP token (incoming calls only)
  PUSH_PROVIDER_FCM          = 3; // Android Firebase Cloud Messaging HTTP v1
  PUSH_PROVIDER_UNIFIED_PUSH = 4; // Android FOSS UnifiedPush endpoint URL
}

message PushTokenRegisterRequest {
  PushProvider provider = 1;
  string token = 2;          // Hex APNs token, FCM token, or UnifiedPush HTTPS URL (max 1024 B)
  bool sandbox = 3;          // True for APNs development builds
  string app_id = 4;         // iOS bundle ID (e.g. "com.decibell.app")
}

message PushTokenRegisterResponse {
  bool success = 1;
  string message = 2;
}

message PushTokenUnregisterRequest {
  PushProvider provider = 1; // UNSPECIFIED = remove all providers for this device
}

message PushTokenUnregisterResponse {
  bool success = 1;
  string message = 2;
}

message CommunityPushTrigger {
  int64 server_id = 1;
  string server_name = 2;
  string channel_id = 3;
  string channel_name = 4;
  int64 message_id = 5;
  int64 sender_uid = 6;
  string sender_name = 7;
  bool encrypted_channel = 8;
  bool mentions_everyone = 9;
  bool mentions_here = 10;
  repeated int64 mentioned_uids = 11;    // Explicit @user mentions & reply target uid
  repeated int64 role_member_uids = 12;  // Members holding any @mentioned role
  repeated int64 all_member_uids = 13;   // Capped; for users with LEVEL_ALL on this channel/server
  string preview_excerpt = 14;           // Empty when encrypted_channel == true (UTF-8, ≤ 200 B)
  bytes encrypted_envelope = 15;         // Optional channel envelope (≤ 2800 B) when encrypted_channel == true
  int64 sent_at = 16;
}
```

*Wire-contract rule (`CLAUDE.md`):* Carry through Community C++ (`protoc`), Central C++ (`protoc`), and Rust (`prost` via `crates/decibell-core/build.rs`), updating any exhaustive `Packet` match arms.

### 5.3 Central Server Changes (`src/server/`)

1. **Schema Migration 9 (`central_schema` version 8 → 9 in `auth_manager.cpp`):**
   ```sql
   CREATE TABLE device_push_tokens (
     device_row_id BIGINT NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
     uid           BIGINT NOT NULL REFERENCES users (uid),
     provider      SMALLINT NOT NULL,
     token         TEXT NOT NULL,
     sandbox       BOOLEAN NOT NULL DEFAULT FALSE,
     app_id        TEXT NOT NULL DEFAULT '',
     updated_at    BIGINT NOT NULL,
     PRIMARY KEY (device_row_id, provider)
   );
   CREATE INDEX device_push_tokens_uid_idx ON device_push_tokens (uid);
   ```
   Also enforce uniqueness/dedup: if the same `(provider, token)` is registered on a new device row (e.g. reinstall), delete any stale row holding that exact token first.
2. **Push Dispatcher (`src/server/push_dispatcher.{hpp,cpp}`):**
   - Runs on a dedicated lightweight async worker (`Boost.Asio` + TLS/HTTP2, bounded queue of e.g. 4096 jobs so slow Apple/Google endpoints never stall Central's IO or DB threads).
   - **Providers configured via env vars** (unset = provider cleanly disabled):
     - APNs: `DECIBELL_APNS_KEY_FILE` (`.p8` ES256), `DECIBELL_APNS_KEY_ID`, `DECIBELL_APNS_TEAM_ID`, `DECIBELL_APNS_BUNDLE_ID`. Uses persistent HTTP/2 (`nghttp2` or minimal HTTP/2 client over Boost.Asio TLS) to `api.push.apple.com:443` and `api.sandbox.push.apple.com:443`. Caches ES256 provider JWT for 45 minutes (Apple allows 60 min).
     - FCM HTTP v1: `DECIBELL_FCM_SERVICE_ACCOUNT_FILE` (JSON). Exchanges RS256 JWT for OAuth2 access token (cached 50 min), POSTs data-only high-priority payloads to `https://fcm.googleapis.com/v1/projects/<id>/messages:send`.
     - UnifiedPush: HTTPS POST (with SSRF private-network guard!) to the user's distributor URL.
   - **Auto-pruning:** Delete token row asynchronously on APNs `410 Unregistered` / `400 BadDeviceToken` or FCM `UNREGISTERED`.
3. **Suppression & Filtering Policy:**
   - **DMs (`DIRECT_MSG`):** Resolve `user_notification_settings` for `SCOPE_DM(sender_uid)` → `SCOPE_GLOBAL`. Suppress if muted or `LEVEL_NOTHING` or `users.presence_status == DND`. Skip any device row currently connected in `SessionManager` with a live non-idle foreground session.
   - **Community messages (`COMMUNITY_PUSH_TRIGGER`):** For each candidate uid (excluding `sender_uid`), evaluate `SCOPE_CHANNEL` → `SCOPE_SERVER` → `SCOPE_GLOBAL`:
     - `muted_until == -1` or `muted_until > now` → skip.
     - `LEVEL_NOTHING` / `LEVEL_MARKERS` → skip.
     - `LEVEL_MENTIONS` (default) → send only if in `mentioned_uids`, or (`mentions_everyone` && `!suppress_everyone`), or (in `role_member_uids` && `!suppress_roles`).
     - `LEVEL_ALL` → send if in `all_member_uids` or mentioned.
   - **Incoming DM Calls (`CALL_SIGNAL` with `INVITE`):** Always bypass desktop-online suppression and send high-priority `APNS_VOIP` (PushKit) + high-priority FCM/UnifiedPush call wake to all registered mobile devices of the callee (unless `DND` or blocked). When caller cancels or another device answers/declines (`CALL_SIGNAL` `CANCEL`/`ACCEPT`/`DECLINE`), send a silent push (`apns-push-type: background` / FCM `call_ended`) so mobile devices stop ringing immediately.
   - **Abuse limits (`abuse_limits.hpp`):** Rate-limit `PUSH_TOKEN_REGISTER_REQ` (e.g., 10 burst / 1 per 10 s per session) and cap `COMMUNITY_PUSH_TRIGGER` fan-out per message (e.g., max 500 target UIDs per trigger, configurable).

### 5.4 Client-Side Zero-Knowledge Push Decryption

- **Payloads (≤ 4 KB APNs/FCM limit):**
  - **E2EE DM:** `{ "v": 1, "kind": "dm", "uid": <recipient_uid>, "sender_uid": ..., "sender_name": "...", "msg_id": ..., "env": "<base64 envelope>" }` (if envelope > 2.8 KB, omit `env` and set `"fetch": true`).
  - **Community message:** `{ "v": 1, "kind": "channel", "uid": ..., "server_id": ..., "server_name": "...", "channel_id": ..., "channel_name": "...", "msg_id": ..., "sender_uid": ..., "sender_name": "...", "enc": true|false, "preview": "...", "env": "..." }`.
  - **Call:** `{ "v": 1, "kind": "call_invite", "call_id": "...", "caller_uid": ..., "caller_name": "...", "sent_at": ... }` (and `"kind": "call_end"`).
- **iOS (`DecibellNSE` Notification Service Extension):**
  - APNs sends `aps: { "alert": { "title": "Decibell", "body": "New message" }, "mutable-content": 1, "sound": "default" }` + custom JSON above.
  - `DecibellNSE` reads the 32-byte `e2ee_local_key` from the shared Keychain Access Group and accesses `<AppGroup>/e2ee/u<uid>.json` (read-only snapshot written atomically via write-to-temp-then-rename so there is never lock contention with the main app!).
  - Calls `decibell_mobile_ffi::decrypt_push_payload(...)`.
  - Replaces `bestAttemptContent.title` / `.body` / `.threadIdentifier` (grouped by DM peer or channel) and uses `INMessage` / Communication Notifications (`INSendMessageIntent`) for sender avatar display!
  - If key is locked, peer identity changed, or envelope omitted → displays safe fallback `"New encrypted message from <sender_name>"`.
- **iOS Incoming Calls (`PushKit` + `CallKit`):**
  - `PKPushRegistryDelegate.didReceiveIncomingPushWith` **must** synchronously invoke `CXProvider.reportNewIncomingCall(with:update:completion:)` (Apple terminates and blacklists apps that ever drop a VoIP push without reporting a call).
  - If the push arrives stale (`now - sent_at > 45s`) or already cancelled, report and immediately end the call as `.unanswered` / `.remoteEnded`, then connect Central via `resume_token` when the user accepts.
- **Android (`DecibellPushService` — FCM + UnifiedPush):**
  - Receives data-only message, runs the same stateless `decrypt_push_payload(...)`.
  - Displays rich `NotificationCompat.MessagingStyle` notifications with conversation shortcuts (`ShortcutManagerCompat`), inline Direct Reply, and Mark as Read actions.
  - On `call_invite`, launches a full-screen incoming call notification (`NotificationCompat.CallStyle.forIncomingCall`) + `Telecom` / foreground ringtone service.

---

## 6. Hardware Stream Video Decode

`decibell-core` already reassembles UDP media fragments, runs FEC/NACK/keyframe recovery, decrypts sealed/MLS frames in place using pooled `FrameBuf`s, and invokes `EventSink::stream_frame` with complete Annex B (H.264/HEVC) or OBU (AV1) access units.

### 6.1 Capability Advertisement
At startup, mobile probes hardware decode support once and caches it in memory:
- **iOS:** `VTIsHardwareDecodeSupported(kCMVideoCodecType_H264 / HEVC / AV1)` (AV1 hardware decode on A17 Pro+ / M3+; H.264 + HEVC on all iOS 17 devices).
- **Android:** `MediaCodecList(REGULAR_CODECS)` scanning for `isHardwareAccelerated == true` (`video/avc`, `video/hevc`, `video/av01`).
- Mobile advertises **hardware-only** codecs in `JOIN_VOICE_REQ` (matching `CLAUDE.md`'s hardware-first codec rule; software fallback only if a stream uses a codec with no HW decoder).

### 6.2 Platform Decoders
- **iOS (`VideoToolboxDecoder.swift`):**
  - Parses Annex B NAL units (SPS/PPS for H.264; VPS/SPS/PPS for HEVC) or AV1 OBU sequence header to build `CMVideoFormatDescription`.
  - Feeds `CMSampleBuffer` directly to `AVSampleBufferDisplayLayer` (simplest zero-copy path, natively supports `AVPictureInPictureController` and ProMotion sync!) or `VTDecompressionSession` → `CVPixelBuffer` → Metal texture if custom zoom/shader scaling is needed.
  - On `discontinuity == true`, flushes the layer and requests a keyframe via `decibell-core`.
- **Android (`MediaCodecDecoder.kt`):**
  - Configures `MediaCodec` in asynchronous callback mode (`setCallback` on a dedicated `HandlerThread`) bound directly to a `Surface` from Compose's `AndroidExternalSurface` (backed by `SurfaceView`, zero CPU copy, lowest power).
  - Supports Android Picture-in-Picture (`enterPictureInPictureMode`) and pinch-to-zoom/pan in fullscreen landscape.

---

## 7. Visual Design System & Mobile UX

### 7.1 Single Source of Truth for Themes
- Themes: **Pure Black** (default), **Pure Black (OLED)**, **Nocturne**, **Matinee** (exact same four as `gpui-client`; never bring back retired Graphite/Console themes).
- `mobile/crates/decibell-theme-gen` reads `crates/decibell-theme` and generates `DecibellTheme.swift` and `DecibellTheme.kt` as compile-time constants (`Color(red:green:blue:opacity:)` / `Color(0xAARRGGBB)`). CI verifies generated files are up to date.
- Fonts: Bundle `IBM Plex Sans` (400/500/600/700) and `JetBrains Mono` (400/500/600/700) static OTF/TTF files directly from `gpui-client/assets/fonts/`.
- Pure Black (OLED) uses true `#000000` backgrounds with crisp hairline dividers and minimal elevation tinting to maximize OLED battery savings and visual clarity.

### 7.2 Navigation & Ergonomics
- **Adaptive shell:**
  - **Phones:** Bottom bar with 4 tabs (`Servers`, `DMs`, `Mentions`, `You`). In `Servers`, horizontal swipe gesture transitions smoothly between `[Server rail + Channel list]` and `[Active Channel]` at 120Hz (with right-edge swipe to `[Members / Pinned / Search]` sheet).
  - **Tablets / iPad:** Native 3-column `NavigationSplitView` / Compose `SupportingPaneScaffold`.
- **Message list invariants (matching desktop):**
  - Keyed by stable message id / client nonce.
  - Loading older history prepends with **0 px visual scroll shift** (anchored to the topmost visible item).
  - Unread divider + "Jump to present" pill when scrolled up.
  - Inline code chips, syntax-highlighted fenced blocks (from `decibell-highlight`), TeX math (from `decibell-tex`), Twemoji/native emoji, reply previews, reaction pills with tactile haptic feedback, image lightbox with ThumbHash instant blur-up placeholder.
- **Persistent Voice/Call Bar:**
  - Slim floating pill docked above the tab bar whenever connected to voice or a P2P call: shows channel/peer name, live speaking indicator, quick Mute + Disconnect buttons.
  - Tap expands into the **Voice & Stream Stage** sheet: participant grid with speaking rings, watched stream tile (tappable to landscape fullscreen), audio output selector (Earpiece / Speaker / Bluetooth), Soundboard sheet, and interactive draggable **2D Spatial Audio Stage**.
- **Regional formatting:** Dates, times, and numbers follow the mobile OS's `Locale` / regional settings (UI text remains English; 12/24h respects Settings → Appearance override).

---

## 8. Security & At-Rest Storage

| Asset | iOS Storage | Android Storage |
|---|---|---|
| 32-byte `e2ee_local_key` | Keychain (`kSecClassGenericPassword`, `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`, shared App Group Keychain Access Group so `DecibellNSE` can read it) | Android Keystore AES-256-GCM master key wrapping the 32-byte key in `EncryptedSharedPreferences` / private file |
| `config.json`, `cert_pins.json`, `e2ee/u<uid>.json` | App Group shared container (`FileManager.containerURL(forSecurityApplicationGroupIdentifier:)`) written atomically (`tmp → rename`) | App internal `filesDir` (`0600`), written atomically (`tmp → rename`) |
| Attachment image cache | In-memory byte-bounded cache only (cleared on memory warning & never persisted across restarts, per standing rule) | In-memory `LruCache` only (never persisted to disk across restarts) |
| Search queries | Memory-only (never stored, per standing rule) | Memory-only |

---

## 9. Development & Testing Workflow (MacBook + Local Stack)

- **Branch:** `mobile-clients` (cut from `gpui-client` once the current working state is clean, or stacked after hoisting `crates/`). Never push half-migrated changes to `main`.
- **Local testing:** Always test against `tools/dev/local-stack.sh` (or the Linux box over LAN/Tailscale) built with `local-central`, using seeded test accounts — never the owner's production account or live servers.
- **Verification bar for every PR/phase:**
  1. `crates/decibell-core`: `cargo test --lib` (host) + cross-compile check for `aarch64-apple-ios`, `aarch64-apple-ios-sim`, and `aarch64-linux-android`.
  2. `gpui-client`: `cargo check --workspace` (ensures hoisted crates never break desktop!).
  3. `mobile`: `cargo test --workspace` (unit tests for `decibell-mobile-state` + `decrypt_push_payload` tests).
  4. Servers (when touching proto/push): Community e2e (`src/community/tests/e2e.py`) + Central e2e (`src/server/tests/e2e.py`) + Central ASan/UBSan + TSan + `load.py` check.
  5. iOS: `xcodebuild test` (Simulator unit + UI smoke tests).
  6. Android: `./gradlew testDebugUnitTest assembleDebug`.
  7. Real-device performance & two-person audio listening checks before each milestone is marked done.

---

## 10. Open Decisions to Confirm Before Phase 3 / Shipping

1. **Apple Developer / Bundle ID & Push Credentials:** Confirm final bundle ID / Android application ID (e.g. `com.decibell.app` or `app.decibell.mobile`), Apple Developer Team ID (required for APNs, PushKit, CallKit, and TestFlight), and Firebase project for Android FCM.
2. **UnifiedPush priority:** Include UnifiedPush in V1 alongside FCM (low extra effort on Central: ~100 lines of HTTPS POST + SSRF guard), or defer UnifiedPush to V1.1? (Design assumes V1-ready wire enum `PUSH_PROVIDER_UNIFIED_PUSH = 4` either way.)
3. **Desktop-active push suppression:** When a user is actively typing on desktop, should mobile suppress non-call pushes immediately, wait ~10–15 seconds, or always notify? (Recommended default: suppress non-call pushes if a desktop session is non-idle; always ring mobile on incoming DM calls.)
