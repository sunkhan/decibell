# Remote Game Takeover (Native Client)

Status: design 2026-12-13. Native client (`gpui-client/` + `crates/decibell-core/`) plus
minimal wire/relay additions (`proto/messages.proto`, `src/community/`, `src/server/`).
Electron is abandoned and not targeted.

## Goals & Owner Decisions (2026-12-13)

Let viewers watching a screen share actively play the streamer's game by sending
low-latency, end-to-end encrypted input to the streamer's PC:

- **Input modes**: Both **keyboard + mouse** (absolute and 3D relative/locked) and
  **virtual gamepad**.
- **Contexts**: Works in both **community voice channel streams** and **P2P DM call
  streams**.
- **Concurrency (couch co-op)**: Multiple viewers may hold virtual gamepads
  simultaneously (up to 4 virtual controller slots, e.g. P2–P4 alongside the host's
  local controller); at most **one** viewer may hold keyboard + mouse at a time.
- **Windows virtual gamepad driver**: Optional **ViGEmBus**. Decibell detects whether
  ViGEmBus is installed when the host enables controller sharing and guides the user
  to install it if absent; keyboard + mouse requires zero external drivers.
- **Linux display server scope**: Hosting remote control on Linux is **Wayland-only**
  (`org.freedesktop.portal.RemoteDesktop` + `/dev/uinput`). X11 sessions can still act
  as viewers and request control of a stream, but cannot host; clients running under
  X11 disable the host setting and display a clear inline notice underneath it.
- **Rollout**: Phased — Phase 1 (consent, E2EE UDP input, KB + absolute mouse MVP),
  Phase 2 (multi-viewer gamepads + 3D pointer-lock relative mouse), Phase 3 (optional
  direct P2P latency shortcut inside voice channels).

### Explicit Non-Goals

- Unattended remote desktop: grants exist only for the life of an active stream and
  require explicit host approval every time.
- Bypassing OS security boundaries: elevated/admin Windows processes (UIPI), Wayland
  compositor consent dialogs, or kernel anti-cheat systems that reject synthetic input.
- Global keyboard hooks on the viewer: input is captured only while the viewer's
  Decibell window is focused and actively controlling a stream, honoring the standing
  "bound keys only" rule (`2026-10-10-global-hotkeys-design.md`).

---

## Architecture Overview

```
Viewer (gpui-client)                                Host (gpui-client)
┌────────────────────────────┐                      ┌────────────────────────────┐
│ FocusView / CallStage      │                      │ Stream Dock / Approval UI  │
│  ├─ GPUI keys + abs mouse  │                      │  ├─ Grant/Revoke per uid   │
│  ├─ Pointer lock (Phase 2) │                      │  └─ Panic-revoke hotkey    │
│  └─ gilrs thread (Phase 2) │                      └─────────────┬──────────────┘
└─────────────┬──────────────┘                                    │
              │ decibell-core::remote_input                       │
              ▼                                                   ▼
┌────────────────────────────┐    TCP (TakeoverSignal)    ┌──────────────────────┐
│ InputSender (coalesce +    │◄──────────────────────────►│ TakeoverHost         │
│  state snapshot + E2EE)    │   Community / Central      │  ├─ Auth table (uid) │
└─────────────┬──────────────┘                            │  ├─ Watchdog (400ms) │
              │ UDP (REMOTE_INPUT / REMOTE_INPUT_SEALED)  │  ├─ Shortcut filter  │
              └──────────────────────────────────────────►│  └─ Focus guard      │
                 Direct P2P (DM) or Relay (Voice)         └──────────┬───────────┘
                                                                     │ bounded try_send
                                                                     ▼
                                                          ┌──────────────────────┐
                                                          │ Injector Thread      │
                                                          │  Win: SendInput /    │
                                                          │       ViGEmBus       │
                                                          │  Lin (Wayland):      │
                                                          │       Portal/uinput  │
                                                          └──────────────────────┘
```

### Module Split

| Layer | Location | Responsibility |
|---|---|---|
| Wire contract | `proto/messages.proto`, `src/common/udp_packet.hpp` | `TAKEOVER_SIGNAL`, `CallSignal::TAKEOVER`, `REMOTE_INPUT`, `REMOTE_INPUT_SEALED` |
| Servers | `src/community/main.cpp`, `src/server/main.cpp` | Channel-scoped signaling relay, authenticated `sender_id` stamping on UDP input, rate limiting |
| Core protocol & crypto | `crates/decibell-core/src/media/{packet.rs,frame_crypto.rs,video_recv.rs}` | `Kind::RemoteInput` MLS sealing, compact UDP framing, non-blocking dispatch off media recv thread |
| Core takeover engine | `crates/decibell-core/src/remote_input/` | Host/viewer state machines, binary snapshot codec, diff engine, shortcut filter, watchdog, OS injectors, `gilrs` reader |
| Global panic hotkey | `crates/decibell-core/src/hotkeys/mod.rs` | New `Action::RevokeRemoteControl` (bound-keys-only) |
| Platform pointer lock | `gpui-client/patches/0055-gpui-pointer-lock.patch`, `decibell-platform` | Foreground-only pointer confinement + raw relative mouse deltas (Phase 2) |
| UI | `gpui-client/crates/decibell-voice/` | Request/grant/revoke UI, active controllers pill, focus-view input routing, viewer HUD & RTT stat |

---

## Security, Trust & Safety Model

Giving another person keyboard and mouse input is equivalent to letting them sit at
the keyboard, so every boundary must fail closed:

1. **Zero server trust**:
   - The host client is the sole authority over `authorized: HashMap<i64 /*uid*/, Grant>`.
   - A compromised community or central server cannot grant control (the host ignores
     all input unless its own local table contains an active `Grant` for that `uid`
     and `session_id`) and cannot forge or modify input packets:
     - **Community voice channels**: `REMOTE_INPUT_SEALED` is AES-256-GCM sealed under
       the sender's MLS media key `K(sender_uid, "remote-input")`. The host verifies
       both the AEAD tag and that `sender_uid` matches the authorized controller.
     - **P2P DM calls**: `REMOTE_INPUT` rides inside `MediaSocket::Sealed`, which is
       already AES-256-GCM authenticated by the Ed25519-verified X25519 call key.
2. **Default off, no persistence**:
   - Requests are rejected by default until the host enables "Allow remote control
     requests" (per stream or opt-in setting; never "auto-accept").
   - Every grant dies automatically when the stream stops, the host leaves voice /
     ends the call, the viewer leaves voice, or the app exits.
3. **Granular capabilities**:
   - `CAP_GAMEPAD` (bit 0): virtual controller only — sandboxed to games, cannot
     interact with the desktop shell.
   - `CAP_KB_MOUSE` (bit 1): keyboard + mouse — clearly flagged in the approval prompt.
   - `CAP_SYS_SHORTCUTS` (bit 2, off by default): allows OS-level chords when
     explicitly toggled by the host.
4. **Concurrency invariants**:
   - At most **1** viewer holds `CAP_KB_MOUSE`. Granting it to another viewer
     atomically revokes `CAP_KB_MOUSE` from the previous holder (leaving their
     `CAP_GAMEPAD` intact if they also had one) and notifies them via `STATE_SYNC`.
   - Up to **4** viewers may hold `CAP_GAMEPAD` simultaneously, each mapped to a
     distinct virtual controller slot (`1..=4`).
5. **Window-focus guard (`CAP_KB_MOUSE`)**:
   - When streaming a specific window (`CaptureTarget::Window(hwnd)` on Windows WGC),
     the injector checks foreground window identity before every KB+mouse injection.
     If another window is focused, KB+mouse injection pauses, all currently held
     synthetic keys/buttons are immediately released, and the viewer is notified
     (`FOCUS_PAUSED`).
   - When streaming a full monitor (or via Wayland portal where foreign window focus
     cannot be queried), the approval prompt explicitly warns: *"Full screen shared —
     viewer can interact with any visible window."*
6. **Dangerous shortcut filter (`CAP_KB_MOUSE`)**:
   - Unless `CAP_SYS_SHORTCUTS` is enabled, the host-side key state machine drops any
     key-down that would complete: `Ctrl+Alt+Delete`, `Alt+Tab`, `Alt+Escape`,
     `Alt+F4`, `Ctrl+Shift+Escape`, `MetaLeft` / `MetaRight` (Win/Super), and
     `Ctrl+Alt+F1..F12` (Linux VT switch).
7. **Host priority (anti-cursor-tug-of-war)**:
   - On Windows, the host injector compares the actual cursor position against its
     last injected position before applying remote mouse movement. If the host moved
     their own physical mouse, remote mouse movement yields for `500 ms` so the host
     can always click Revoke effortlessly.
8. **Panic-revoke hotkey**:
   - `Action::RevokeRemoteControl` added to `crates/decibell-core/src/hotkeys/mod.rs`
     (uses the existing bound-keys-only backends: `RegisterHotKey` on Windows,
     `GlobalShortcuts` portal on Wayland).
   - Default binding suggested during first takeover enable (e.g. `Ctrl+Shift+Backspace`);
     pressing it immediately revokes all active controllers, releases all synthetic
     keys/buttons/axes, destroys virtual gamepads, and emits a confirmation cue.
9. **Dead-man watchdog (stuck-key prevention)**:
   - While ≥1 controller is active, a lightweight watchdog ticks every `100 ms`.
   - If a controller is silent for `> 400 ms` (network blip, viewer crash, alt-tab),
     all held synthetic keys, mouse buttons, and gamepad inputs for that controller are
     released to neutral immediately. The grant stays alive so play resumes seamlessly
     when packets return (auto-revoked only if the viewer leaves the channel/call or
     explicitly releases).
10. **Anti-spam**:
    - After the host clicks Decline or Revoke on a viewer, repeat `REQUEST` signals
      from that `uid` are silently ignored locally for `10 s`.

---

## Wire Protocol

### 1. TCP Signaling (`proto/messages.proto`)

Add one shared message carried by both servers:

```protobuf
// PacketType: TAKEOVER_SIGNAL = 200 (client → community → target client in voice)
// CallSignal.Kind: TAKEOVER = 13   (client → central → peer in answered DM call)

enum TakeoverCaps {
  TAKEOVER_CAP_NONE          = 0;
  TAKEOVER_CAP_GAMEPAD       = 1;  // virtual controller
  TAKEOVER_CAP_KB_MOUSE      = 2;  // keyboard + mouse
  TAKEOVER_CAP_SYS_SHORTCUTS = 4;  // allow OS shortcuts (with KB_MOUSE)
}

message TakeoverSignal {
  enum Kind {
    REQUEST        = 0;  // viewer → host: asks for requested_caps
    CANCEL_REQUEST = 1;  // viewer → host: withdraws pending request
    GRANT          = 2;  // host → viewer: grants caps + session_id + gamepad_slot
    DENY           = 3;  // host → viewer: declines request
    REVOKE         = 4;  // host → viewer: ends grant immediately
    RELEASE        = 5;  // viewer → host: voluntarily yields control
    STATE_SYNC     = 6;  // host → viewer: focus paused/resumed, caps changed, slot changed
  }
  Kind kind = 1;
  int64 from_uid = 2;       // server-stamped (community / central); client value ignored
  int64 target_uid = 3;     // routing target in community voice; implied in DM calls
  uint32 session_id = 4;    // host-minted random non-zero ID per grant
  uint32 caps = 5;          // bitmask of TakeoverCaps
  uint32 gamepad_slot = 6;  // 0 = none, 1..4 = assigned virtual controller slot
  bool paused = 7;          // STATE_SYNC: true while host window focus guard is paused
  string reason = 8;        // optional short machine tag ("stream_ended", "driver_missing", ...)
}
```

- **Community server (`src/community/main.cpp`)**: On `TAKEOVER_SIGNAL`, authenticate
  session, verify both `from_uid` and `target_uid` are in the **same voice channel**,
  overwrite `from_uid` with the authenticated session's `uid`, pace with the existing
  per-session `rate_bucket`, and forward to `target_uid`'s session(s) in that voice
  channel. Nothing is persisted.
- **Central server (`src/server/main.cpp`)**: Add `case K::TAKEOVER:` alongside
  `K::STREAM_START` / `K::STREAM_STOP` in `SessionManager::route_call_signal` (only
  forwarded when `c.answered` is true, between the two active call devices).
- **Stream metadata hint**: Add `bool takeover_enabled = ...` to `StreamInfo` and
  `CallStreamMeta` (default `false` — degrades safely on older servers because proto3
  defaults omitted bools to `false`).

### 2. UDP Input Plane (`src/common/udp_packet.hpp` & `crates/decibell-core/src/media/`)

Add two `UdpPacketType` values on the **media UDP socket**:

| Value | Name | Path | Encryption |
|---|---|---|---|
| `12` | `REMOTE_INPUT` | P2P DM calls | Outer `MediaSocket::Sealed` (AES-256-GCM + replay window) |
| `13` | `REMOTE_INPUT_SEALED` | Community voice channels | Inner MLS `Kind::RemoteInput` (AES-256-GCM + 2048-entry replay window) |

Packet layout (`#pragma pack(push, 1)`):

```c++
constexpr uint16_t REMOTE_INPUT_MAX_PAYLOAD = 256;

struct UdpRemoteInputPacket {
    uint8_t  packet_type;               // REMOTE_INPUT (12) or REMOTE_INPUT_SEALED (13)
    char     sender_id[SENDER_ID_SIZE]; // upstream: UDP key; downstream: decimal uid
    char     target_id[SENDER_ID_SIZE]; // host's decimal uid, NUL-padded
    uint16_t sequence;                  // wrapping sequence number
    uint16_t payload_size;              // <= REMOTE_INPUT_MAX_PAYLOAD (256)
    uint8_t  payload[REMOTE_INPUT_MAX_PAYLOAD];
};
// Header = 1 + 32 + 32 + 2 + 2 = 69 bytes. Max datagram = 325 bytes.
```

- **Community relay rules (`src/community/main.cpp`)**:
  - Accept only `REMOTE_INPUT_SEALED` (never plaintext `REMOTE_INPUT`) on the
    community relay, matching the strict MLS voice-channel policy.
  - Validate `bytes_recvd >= 69`, `payload_size <= 256`, and
    `bytes_recvd == 69 + payload_size`.
  - Authenticate `sender_id` as a live session's UDP key (`find_session_by_token`),
    verify sender and `target_id` share the **same voice channel**, and **overwrite
    `sender_id` with the sender's decimal `uid`** (zero-padded, never leaking the
    UDP key to the streamer).
  - Forward to `target_id`'s bound media UDP endpoint (`target->media_udp_path.bound()`).
  - Cap per-session input relay rate (e.g. 500 pkt/s burst / 300 pkt/s sustained) so a
    misbehaving client cannot flood a host.
- **MLS sealing (`crates/decibell-core/src/media/frame_crypto.rs`)**:
  - Add `Kind::RemoteInput` with HKDF label `b"remote-input"`.
  - Payload envelope (identical to `AUDIO_SEALED`, 28 B overhead):
    `[epoch: u32 LE][counter: u64 LE][ciphertext][16 B GCM tag]`
  - Nonce: `counter` (LE, zero-prefixed to 12 B), drawn from its own process-wide
    monotonic atomic counter initialized randomly.
  - AAD: `packet_type (1) || sender_uid (32) || target_uid (32) || sequence (2)`.
  - Host verifies with `KeyRing::open_remote_input(sender_uid, ...)` using a per-sender
    2048-entry `ReplayWindow`.
- **Receive-path isolation (`crates/decibell-core/src/media/video_recv.rs`)**:
  - `VideoRecvPath::on_datagram` recognizes `REMOTE_INPUT` (when `ring.is_none()`) or
    `REMOTE_INPUT_SEALED` (when `ring.is_some()`), opens/parses into a stack-allocated
    `RemoteInputDatagram` (zero heap allocation), and pushes it via bounded `try_send`
    (capacity 32) to the host injector thread. Video reassembly and audio are never
    blocked by OS input calls.

### 3. Compact Binary Input Payload (Inside Ciphertext)

Designed so **packet loss self-heals on the very next packet** instead of leaving stuck
keys or buttons:

```
Offset  Size  Field
0       1     version (= 1)
1       4     session_id (u32 LE) — must match host's active Grant.session_id
5       1     flags:
                bit 0: HAS_KB
                bit 1: HAS_MOUSE
                bit 2: HAS_GAMEPAD
                bit 3: MOUSE_RELATIVE (0 = absolute normalized, 1 = relative delta)
6       4     client_ts_ms (u32 LE, monotonic ms for RTT/jitter diagnostics)

If HAS_KB:
        1     held_count (0..=16)
        2*N   held_keys ([u16 LE; held_count]) — canonical evdev keycodes from hotkeys/keys.rs
        1     tap_count (0..=8)  — keys pressed AND released within one send tick
        2*M   tap_keys  ([u16 LE; tap_count])

If HAS_MOUSE:
        1     buttons (u8 bitmask: bit 0=L, 1=R, 2=M, 3=X1, 4=X2)
        2     x (i16 LE: 0..=32767 normalized if absolute; dx delta if relative)
        2     y (i16 LE: 0..=32767 normalized if absolute; dy delta if relative)
        2     wheel_y (i16 LE: 1/120th detent units)
        2     wheel_x (i16 LE: 1/120th detent units)

If HAS_GAMEPAD:   (fixed 16 bytes — full Xbox-360 / XInput state snapshot)
        2     buttons (u16 LE: D-pad U/D/L/R, Start, Back, LS, RS, LB, RB, Guide, A, B, X, Y)
        1     left_trigger  (u8: 0..=255)
        1     right_trigger (u8: 0..=255)
        2     left_stick_x  (i16 LE)
        2     left_stick_y  (i16 LE)
        2     right_stick_x (i16 LE)
        2     right_stick_y (i16 LE)
        4     reserved / padding (= 0)
```

Max payload size: `10 + (1 + 32 + 1 + 16) + 9 + 16 = 85 bytes` (+ 28 B MLS overhead =
`113 bytes`, well inside `REMOTE_INPUT_MAX_PAYLOAD = 256`).

- **State diffing on host**:
  - Keys: host compares `held_keys` against `prev_held_keys` → injects `KeyDown` for
    additions, `KeyUp` for removals, and `KeyDown`+`KeyUp` for any `tap_keys` (deduped
    by `sequence` so reordered old packets are ignored).
  - Mouse buttons: bitmask diff against `prev_buttons` → `Down`/`Up` transitions.
  - Relative mouse & scroll: applied only when `sequence` is strictly newer than
    `last_rel_seq` (prevents out-of-order stale deltas from jerking the camera).
  - Gamepad: applied verbatim whenever `sequence` is strictly newer than `last_pad_seq`.
- **Viewer send pacing (zero idle wakeups)**:
  - Key / mouse-button / gamepad-button edges flush immediately.
  - Continuous axes (mouse motion, scroll, analog sticks/triggers) coalesce to **125 Hz**
    (8 ms) while changing (configurable up to 250 Hz for high-refresh streams).
  - A `150 ms` heartbeat sends the current held state **only while a grant is active**
    so the host watchdog never false-triggers while the player holds W or sits still.
  - When no grant is active, **zero threads and zero timers run**.

---

## Platform Backends

### Host Injection (`crates/decibell-core/src/remote_input/`)

#### Windows (`inject_win.rs`)

- **Keyboard**: `SendInput` with `INPUT_KEYBOARD` and `KEYEVENTF_SCANCODE` (plus
  `KEYEVENTF_EXTENDEDKEY` for `0xe0xx` codes), converting canonical evdev codes via
  the existing lookup table in `crates/decibell-core/src/hotkeys/keys.rs`. Using
  hardware scancodes ensures physical WASD works across keyboard layouts (QWERTY,
  AZERTY, Turkish-Q, etc.).
- **Mouse**:
  - *Absolute*: query the captured target's current screen rect (`GetClientRect` +
    `ClientToScreen` for `CaptureTarget::Window(hwnd)`, or `GetMonitorInfoW` for
    `CaptureTarget::Monitor(hmonitor)`), map `(x / 32767, y / 32767)` into virtual
    desktop coordinates (`SM_XVIRTUALSCREEN..SM_CXVIRTUALSCREEN`), and call
    `SendInput` with `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
  - *Relative*: `SendInput` with `MOUSEEVENTF_MOVE` and `(dx, dy)`.
  - *Buttons & wheel*: `MOUSEEVENTF_LEFTDOWN/UP`, `RIGHT`, `MIDDLE`, `XDOWN/UP`,
    `MOUSEEVENTF_WHEEL`, `MOUSEEVENTF_HWHEEL`.
- **Focus guard**: If capturing an `HWND`, check `GetForegroundWindow() == hwnd`
  (or same owner/popup via `GetAncestor(fg, GA_ROOTOWNER) == hwnd`) before injecting
  KB+mouse; pause & release held inputs if unfocused.
- **Gamepad (Phase 2 — optional ViGEmBus)**:
  - Connect dynamically to the installed ViGEmBus driver (e.g. `vigem-client`, MIT
    license, zero hard install dependency).
  - `probe_gamepad_backend() -> GamepadBackendStatus` checks driver presence once
    when the host opens takeover settings or enables Gamepad sharing:
    - `Available` → up to 4 virtual Xbox 360 targets (`Xbox360Wired`) are plugged in
      lazily per granted `gamepad_slot` and unplugged immediately on revoke/stream end.
    - `DriverMissing` → UI explains that Windows requires ViGEmBus for virtual
      controllers, provides an install link + "Re-check" button, and keeps KB+Mouse
      fully usable.

#### Linux (`inject_linux.rs` — Wayland host only)

- **Session gate**: Host injection is enabled only when running in a Wayland session
  (`WAYLAND_DISPLAY` set / `XDG_SESSION_TYPE=wayland`). Under X11, `host_support()`
  returns `Unsupported { reason: "x11" }`: the host cannot enable remote control or
  accept grants (incoming `REQUEST` signals are rejected with `reason = "unsupported"`),
  while viewer-side requesting and input capture remain fully supported.
- **Wayland KB+Mouse**:
  - Uses `org.freedesktop.portal.RemoteDesktop` over D-Bus (`zbus`, already a core
    dependency).
  - **Session coupling**: When a user starts a stream on Wayland with remote control
    enabled (or upgrades a stream), open a combined `RemoteDesktop` + `ScreenCast`
    portal session (`CreateSession` → `RemoteDesktop.SelectDevices(KEYBOARD | POINTER)`
    → `ScreenCast.SelectSources` → `RemoteDesktop.Start`). This shows **one** native
    KDE/GNOME consent dialog and gives us the PipeWire `node_id` so
    `NotifyPointerMotionAbsolute(session, node_id, x, y)` maps directly onto the
    shared window or monitor with zero coordinate drift!
  - If the user started streaming *without* remote control enabled and later grants
    KB+mouse, prompt to either open a standalone `RemoteDesktop` portal session (for
    relative/keyboard) or restart the stream with combined portal permissions (for
    window-mapped absolute pointer).
  - Injects via `NotifyKeyboardKeycode` (evdev codes directly from `hotkeys/keys.rs`),
    `NotifyPointerMotion` (relative), `NotifyPointerMotionAbsolute`,
    `NotifyPointerButton` (Linux `BTN_LEFT/RIGHT/MIDDLE/SIDE/EXTRA`), and
    `NotifyPointerAxis` / `NotifyPointerAxisDiscrete`.
- **Gamepad (Phase 2 — `uinput`, Wayland host only)**:
  - Creates virtual evdev Xbox-360-layout gamepads via `/dev/uinput` (pure Rust
    `evdev` crate, MIT/Apache-2.0): standard `BTN_SOUTH/EAST/NORTH/WEST`, `BTN_TL/TR`,
    `BTN_SELECT/START/MODE`, `BTN_THUMBL/THUMBR`, `ABS_X/Y/RX/RY` (`-32768..32767`),
    `ABS_Z/RZ` (`0..255`), `ABS_HAT0X/Y` (`-1..1`).
  - `probe_gamepad_backend()` checks write access to `/dev/uinput`. If `EACCES`, UI
    shows the one-line udev/group setup instruction while keeping KB+Mouse available.

### Viewer Capture (`gpui-client`)

- **Keyboard (Phase 1)**:
  - Reads physical key codes exposed by `gpui-client/patches/0012-gpui-physical-key-codes.patch`
    in `FocusView` (and `CallStage`) while focused and controlling.
  - Maps DOM `KeyboardEvent.code` → canonical evdev `u16` via `hotkeys/keys.rs`.
  - Intercepts the viewer's local release chord (`Ctrl+Alt+Escape` or `Shift+Escape`)
    locally so the viewer can always exit control / unlock the cursor.
- **Absolute Mouse (Phase 1)**:
  - Handles `MouseMoveEvent`, `MouseDownEvent`, `MouseUpEvent`, `ScrollWheelEvent` on
    `FocusView`.
  - Computes the exact letterboxed video rect inside `FocusView` bounds (from stream
    aspect ratio and `Fit::Contain`), normalizes cursor `(x, y)` to `0..=32767`, and
    ignores clicks in the letterbox bars.
- **Pointer Lock / Relative Mouse (Phase 2)**:
  - Small GPUI patch (`gpui-client/patches/0055-gpui-pointer-lock.patch`) adding
    `Window::set_pointer_lock(bool)` and a `RawMouseDelta { dx: f32, dy: f32 }` event:
    - *Windows*: `ClipCursor` to client rect + `ShowCursor(FALSE)` + foreground-only
      `RegisterRawInputDevices` for mouse (`RID_INPUT` without `RIDEV_INPUTSINK` —
      never receives input while unfocused!), auto-releasing on `WM_KILLFOCUS`.
    - *Wayland*: `zwp_pointer_constraints_v1::lock_pointer` +
      `zwp_relative_pointer_manager_v1::get_relative_pointer`.
    - *X11*: `XGrabPointer` + `XI_RawMotion` (or cursor-warp fallback), auto-releasing
      on `FocusOut`.
- **Gamepad (Phase 2)**:
  - `gilrs` (MIT/Apache-2.0) running on a dedicated `decibell-gamepad-in` thread
    spawned **only while the viewer holds an active `CAP_GAMEPAD` grant**.
  - Normalizes any connected controller (Xbox, DualSense, Switch Pro, generic SDL
    mappings) to the standard 16-byte wire gamepad snapshot.

---

## UX Design (`gpui-client/crates/decibell-voice/`)

### Host Experience
- **Go Live dialog (`go_live.rs`), Settings & Stream Dock (`dock.rs`)**:
  - Toggle: **"Allow remote control requests"** (default **Off**). On Wayland, turning
    this on in Go Live opens the combined `RemoteDesktop` + `ScreenCast` portal session
    upfront so no second dialog interrupts gameplay later.
  - **On Linux X11**: the toggle is disabled (off) in both Go Live and Settings, with a
    muted inline notice directly underneath it:
    *"Hosting remote control on Linux requires a Wayland session. You can still request
    control of someone else's stream."*
- **Incoming request**:
  - Inline banner in the voice stage / dock (plus OS attention/toast if unfocused):
    `<Name> wants to control your stream` with **[Gamepad]**, **[KB + Mouse]**, and
    **[Decline]** buttons.
  - Hovering/selecting **[KB + Mouse]** shows a concise warning when streaming a full
    monitor ("Full screen shared — viewer can interact with any window").
- **Active takeover HUD**:
  - Compact accent pill in the stream dock: e.g. `2 controlling · Revoke all` (with
    tooltip showing the panic-revoke hotkey).
  - Clicking the pill opens a popover listing each active controller, their badges
    (`P2 Gamepad`, `KB+M`), live input RTT, per-capability toggles, and individual
    **Revoke** buttons.

### Viewer Experience
- **Requesting control**:
  - When a watched stream advertises `takeover_enabled`, `FocusView` (and DM
    `CallStage`) shows a **[Take Over]** button in the dock with a menu to request
    **Gamepad** or **Keyboard & Mouse** (or both).
- **While controlling**:
  - Subtle accent ring around the video surface + slim top status chip (auto-fades
    after 3 s like existing `FocusView` overlays):
    - `Controlling <Name> (KB+M · Abs) — Shift+Esc to release`
    - `Gamepad P2 active`
    - `Paused — waiting for host's game window` (when `FOCUS_PAUSED` is set).
  - Clicking the video engages KB+Mouse capture; pressing `Shift+Esc` (or `Ctrl+Alt+Esc`)
    releases pointer/keyboard capture back to Decibell without giving up the grant
    (clicking the video re-engages; clicking **Release** in the dock ends the grant).
  - Phase 2 toggle in the dock (and shortcut, e.g. `Ctrl+Alt+L`): switch between
    **Cursor (Absolute)** and **3D Mouse (Locked)**.
  - Existing `StatsOverlay` adds an `Input RTT` row when controlling.

---

## Resource & Performance Budget

Honoring the standing GPUI resource rules (`CLAUDE.md`):

- **At rest (no active takeover)**: 0 extra threads, 0 timers, 0 `gilrs` contexts, 0
  `uinput`/`ViGEm` handles, 0 RAM overhead.
- **Active takeover hot path**:
  - Zero heap allocation per UDP input packet on both viewer send and host recv.
  - Input events never trigger GPUI layout or paint (`VideoView` still paints 0 times
    per frame; only grant/revoke/pause transitions call `cx.notify()`).
  - Host injection runs on its own thread fed by a bounded `try_send(32)` channel from
    `video_recv`, so neither video decode nor voice audio jitter can be affected.
  - Bandwidth: ~10–25 KB/s per active controller at 125 Hz (negligible next to 4–20
    Mbps video).

---

## Phased Implementation Plan

### Phase 1 — Foundation & Keyboard / Absolute Mouse MVP
1. **Wire & servers**: Add `TAKEOVER_SIGNAL`, `CallSignal::TAKEOVER`,
   `REMOTE_INPUT`, `REMOTE_INPUT_SEALED` in `proto/messages.proto`,
   `src/common/udp_packet.hpp`, `src/community/main.cpp`, and `src/server/main.cpp`
   + e2e tests in `src/community/tests/e2e.py` and `src/server/tests/e2e.py`.
2. **Core crypto & UDP**: Add `Kind::RemoteInput` in `frame_crypto.rs`, packet codec
   in `media/packet.rs`, and non-blocking `video_recv.rs` dispatch.
3. **Core engine (`crates/decibell-core/src/remote_input/`)**:
   - Host & viewer state machines, binary snapshot codec + diffing, shortcut filter,
     400 ms dead-man watchdog, `Action::RevokeRemoteControl` hotkey.
   - Windows `SendInput` + WGC `HWND` focus guard + local mouse yield.
   - Linux Wayland `RemoteDesktop` portal (combined with `ScreenCast`); X11 returns
     host-unsupported and renders the inline notice under the setting while keeping
     viewer-side control enabled.
4. **Native UI (`gpui-client/crates/decibell-voice/`)**:
   - Host Go Live toggle, approval banner, active controllers pill/popover.
   - Viewer Request button, `FocusView` + `CallStage` KB & absolute mouse capture,
     status chip, and `StatsOverlay` input RTT.

### Phase 2 — Full Gaming (Gamepad Co-op & 3D Relative Mouse)
1. **Virtual gamepads**:
   - Viewer `gilrs` capture thread (spawned only while granted `CAP_GAMEPAD`).
   - Linux `/dev/uinput` multi-slot virtual Xbox 360 device manager (up to 4 slots) +
     permission probe UX.
   - Windows optional ViGEmBus client + driver-missing probe & install guidance UX.
2. **3D Relative Mouse / Pointer Lock**:
   - `gpui-client/patches/0055-gpui-pointer-lock.patch` (Win32 `ClipCursor` +
     foreground `WM_INPUT`, Wayland `pointer-constraints` + `relative-pointer`,
     X11 `XGrabPointer` + `XI_RawMotion`).
   - Absolute ↔ Locked toggle in `FocusView`.
3. **Optional polish**: Controller rumble feedback (`host → viewer`).

### Phase 3 — Latency Polish (Optional)
- Inside community voice channels, optionally upgrade an active takeover pair to a
  direct STUN-punched `MediaSocket::Sealed` input/video path (reusing
  `crates/decibell-core/src/media/{stun,punch,media_socket}.rs`), falling back
  transparently to the community relay when symmetric NAT blocks hole-punching.

---

## Verification Plan

- **Core unit tests (`crates/decibell-core && cargo test --lib`)**:
  - Snapshot binary codec round-trip and malformed-packet rejection.
  - Held-key diffing under simulated packet loss, reordering, and single-tick taps.
  - Shortcut filter coverage (all blocked OS combos + `CAP_SYS_SHORTCUTS` bypass).
  - Dead-man watchdog neutral release after 400 ms silence.
  - MLS `Kind::RemoteInput` seal/open, replay rejection, wrong-`sender_uid` rejection.
  - Concurrency invariants (4 gamepad slots, single KB+Mouse atomic handoff).
- **Server e2e tests (`src/community/tests/e2e.py`, `src/server/tests/e2e.py`)**:
  - `TAKEOVER_SIGNAL` cross-channel rejection, `from_uid` stamping, rate limiting.
  - `REMOTE_INPUT_SEALED` relay auth, `sender_id` overwrite (never leaks UDP key),
    plain `REMOTE_INPUT` rejected on community relay.
  - `CallSignal::TAKEOVER` routed only in answered DM calls.
- **Owner live checks (Windows + Linux, added to `gpui-client/docs/windows-owner-checks.md`)**:
  - Phase 1: KB + absolute mouse in a windowed game (verify WGC focus guard pauses on
    Alt+Tab), panic-revoke hotkey while fullscreen, zero idle CPU/wakeups (`tools/perf/`).
  - Phase 2: 2-player couch co-op via virtual gamepads (Linux `uinput` + Windows
    ViGEmBus present/missing flows), 3D FPS camera look with pointer lock.
