# Direct P2P Unlimited File Transfers — Design

**Date:** 2026-12-24
**Status:** Implementing on `main` (native GPUI client `gpui-client/` + `crates/decibell-core/` + central signaling `src/server/` + `proto/messages.proto`).

## Goals & Decisions

Let two online Decibell users send **unlimited-size files, multi-file batches, and entire folders** directly peer-to-peer—end-to-end encrypted, at full line speed, with zero server storage or bandwidth cost:

- **Transport**: Custom reliable, congestion-controlled UDP bulk transfer (512-bit SACK bitmap + AIMD slow-start/fast-retransmit + receiver flow control + speed pacing) layered directly on top of the existing `MediaSocket::Sealed` (AES-256-GCM + replay window), `stun.rs`, `punch.rs`, and Ed25519-authenticated ephemeral X25519 key exchange. **Zero new external crate dependencies.**
- **Scope**: Single files, multi-file selections, and folder trees—streamed via an in-band encrypted manifest (no temporary zipping to disk), with per-file SHA-256 end-to-end verification and byte-exact prefix-verified resume.
- **Independence from voice**: Each transfer binds its own ephemeral UDP socket and runs independently of `VoiceEngine`. Users can transfer multi-gigabyte files *while* in a community voice channel or DM call, and can run multiple transfers concurrently.
- **Privacy & Trust**:
  - Central only relays signaling (`P2P_TRANSFER_SIGNAL`), gated by `check_dm_allowed` and `is_user_visible`; zero file bytes touch central and nothing is persisted.
  - **IP privacy on offer**: The recipient never binds a socket, sends STUN, or reveals any IP candidate until they explicitly click **Accept**.
  - **Fail-closed E2EE authentication**: Ephemeral X25519 keys are signed with the sender's/recipient's Ed25519 E2EE identity under domain `"decibell-p2p-xfer-v1"` and verified against the peer's TOFU-pinned key before deriving session keys (matching `e2ee/call_auth.rs`). Pinned/keyed peers fail closed; unkeyed peers display a clear "Not verified" badge.
  - **Manifest binding**: The receiver verifies that the encrypted manifest's `file_count` and `sum(size_bytes)` match the `OFFER` summary before writing a single byte, preventing bait-and-switch offers.
  - **Path safety**: Every relative path in a batch/folder manifest is strictly sanitized (rejecting absolute paths, `..`, Windows drive letters, NUL/control chars, reserved Windows device names, and symlinks) so files can never escape the chosen destination directory.
- **Zero idle cost**: When no transfer is active or pending, there are zero background threads, zero open UDP sockets, and zero timers. Pausing a transfer tears down its UDP socket cleanly; resuming re-punches with a fresh ephemeral keypair.
- **UX entry points**:
  - DM header "Send file (P2P)" button + drag-and-drop onto a DM conversation.
  - User context menu ("Send file…") on any online user (DM, Friends, community members, voice rosters).
  - Incoming offer prompt (banner/modal + Transfers panel offer row) with **Accept** (auto-save to Downloads folder), **Save as…**, and **Decline**—never auto-accepting unsolicited files.
  - Live progress, speed, ETA, Pause/Resume/Cancel, speed caps (`Settings → Network`), risky-file confirmation on Open, taskbar progress, and quit guard integrated seamlessly into the existing title-bar **Transfers** panel.

---

## Architecture

### 1. Signaling (`proto/messages.proto` + `src/server/`)

`Packet.Type P2P_TRANSFER_SIGNAL = 240`, payload `P2pTransferSignal p2p_transfer_signal = 240`.

```
Sender                               Central (relay only)                           Recipient (devices 1..N)
──────                               ────────────────────                           ────────────────────────
scan files/folder -> manifest
bind 1 UDP socket, STUN + host IPs
X25519 keygen + Ed25519 sign
OFFER {pub_key, sig, candidates,
       display_name, count, bytes,   ──▶ check_dm_allowed, is_user_visible,
       preview_items[<=8]}               fan-out to all online devices ───────────▶ show incoming offer UI
                                                                                    (zero UDP/STUN yet)

                                                                                    user clicks Accept:
                                                                                    bind UDP, STUN + host IPs
                                                                                    X25519 keygen + Ed25519 sign
                                     ◀── ACCEPT {pub_key, sig, candidates} ──────── verify sender sig
                                         ├─ winning device claims transfer
                                         └─ other devices get ACCEPTED_ELSEWHERE
verify recipient sig
HKDF -> SocketKeys -> MediaSocket::Sealed                                           HKDF -> SocketKeys -> MediaSocket::Sealed
punch() ◀═══════════════════════════════ sealed UDP PINGs ═════════════════════════▶ punch()
stream encrypted manifest + files ══════ reliable SACK-UDP over MediaSocket ══════▶ verify manifest + write .part + SHA-256
```

**Signal kinds (`P2pTransferSignal.Kind`)**:
- `OFFER = 0` — sender → all recipient devices.
- `ACCEPT = 1` — winning recipient device → sender (central sends `ACCEPTED_ELSEWHERE` to recipient's other devices).
- `DECLINE = 2` — recipient → sender (central sends `DECLINED_ELSEWHERE` to recipient's other devices).
- `CANCEL = 3` — either side aborts before or during transfer.
- `PAUSE = 4` — either side pauses; both close UDP sockets cleanly while keeping `.part` files and manifest state.
- `RESUME = 5` — either side initiates resume with fresh ephemeral `pub_key`, `pub_key_sig`, `candidates`, `resume_epoch`, and optional `(resume_item_index, resume_byte_offset)`.
- `RESUME_ACCEPT = 6` — responder accepts resume with fresh ephemeral `pub_key`, `pub_key_sig`, `candidates`, and `resume_epoch`.
- `PEER_OFFLINE = 7` — central → sender (recipient offline or invisible).
- `NOT_ALLOWED = 8` — central → sender (`check_dm_allowed` refused).
- `ACCEPTED_ELSEWHERE = 9` — central → recipient's other devices.
- `DECLINED_ELSEWHERE = 10` — central → recipient's other devices.

Central tracks active/pending transfers in `SessionManager::p2p_transfers_` (max 16 pending/active per sender, swept after 120 s unanswered or 24 h paused/detached; reattaches by `device_id` on reconnect; paced via `call_bucket_`).

### 2. Cryptographic Key Schedule (`crates/decibell-core/src/p2p_transfer/crypto.rs`)

- **Authentication**:
  `sig = Ed25519(sign_priv, "decibell-p2p-xfer-v1" ‖ 0 ‖ transfer_id ‖ 0 ‖ resume_epoch_le32 ‖ from_uid_le64 ‖ to_uid_le64 ‖ pub_key)`
- **Session key derivation** (fresh on initial connect and on every resume epoch):
  `shared = X25519(local_secret, peer_pub)`
  `prk = HKDF-Extract(salt = transfer_id, ikm = shared)`
  `okm = HKDF-Expand(prk, info = "decibell-p2p-xfer-v1|<lower_uid>|<higher_uid>|<resume_epoch>", 72 B)`
  Split into `a→b` `(32 B key, 4 B salt)` and `b→a` `(32 B key, 4 B salt)` → `SocketKeys` for `MediaSocket::Sealed`.

### 3. Reliable Bulk UDP Protocol (`crates/decibell-core/src/p2p_transfer/transport.rs`)

Inner datagram types (`0x40..=0x44`, disjoint from `PACKET_TYPE_PING = 5` and audio/video `0..=11`):
- `0x40 DATA`: `[type:1][seq:u64 LE][flags:u8][len:u16 LE][payload: 0..=1200 B]` (max inner 1212 B ≤ `MAX_INNER` 1245 B). Flags: `FIN = 0x01`.
- `0x41 ACK`: `[type:1][cum_ack:u64 LE][rwnd_pkts:u32 LE][echo_ts_us:u32 LE][sack_bitmap: 8 × u64 LE]` (81 B total; 512-packet SACK window beyond `cum_ack`).
- `0x42 CTRL`: `[type:1][ctrl_kind:u8][arg0:u64 LE][arg1:u64 LE][extra_len:u16 LE][extra: 0..=64 B]`
  - `HELLO_RESUME = 1`: receiver → sender right after punch: `(resume_item_index, resume_byte_offset, prefix_sha256[32])`.
  - `BATCH_COMPLETE = 2`: receiver → sender once every file's SHA-256 verified and renamed.
  - `ABORT = 3`: either side sends fatal error / cancel / pause reason immediately over UDP in addition to central signal.

**Congestion & Flow Control**:
- Slow start (`cwnd` starts at 16 pkts, grows +1 per newly acked pkt up to `ssthresh`, max 1024 pkts).
- Congestion avoidance: +1 pkt per RTT (`cwnd += acked / cwnd`).
- Loss detection: 3 packets selectively ACKed past an unacked `seq` → fast retransmit + `ssthresh = max(cwnd / 2, 8)`, `cwnd = ssthresh` (one reduction per RTT).
- Timeout RTO: Jacobson-Karels SRTT/RTTVAR (`clamp(100 ms, 3000 ms)`), exponential backoff on consecutive timeouts; peer silence > 20 s fails transfer cleanly (preserving `.part` for resume).
- Receiver flow control: sender respects `min(cwnd, rwnd_pkts)` so fast LAN senders never overrun disk I/O.
- Speed cap pacing: respects configured `upload_speed_bps` (sender) and `download_speed_bps` (receiver via `rwnd`/ACK pacing or receive throttle) from Settings → Network.

### 4. In-Band Batch Framing & Integrity (`crates/decibell-core/src/p2p_transfer/framing.rs`)

Carried over the ordered reliable byte stream:
1. **Manifest Header**: `[magic "DBP2P1" (6 B)][version u8 = 1][manifest_len u32 LE][manifest JSON]`
   - Receiver validates `manifest.file_count == offered_file_count`, `sum(size_bytes) == offered_total_bytes`, and sanitizes every `rel_path`.
2. **Per-File Stream** (starting at validated `resume_item_index` and `resume_byte_offset`):
   - `[0x01][item_index:u32 LE][start_offset:u64 LE][file_size:u64 LE]`
   - Raw bytes `file_size - start_offset` streamed directly from file → transport → `<final>.part`, updating `Sha256` incrementally.
   - `[0x02][item_index:u32 LE][sha256: 32 B]`
   - Receiver verifies SHA-256, flushes, and atomically renames `<final>.part` → `<final>`.
3. **Batch End**: `[0x03]` → receiver replies with `CTRL::BATCH_COMPLETE`.

### 5. UI & Transfers Panel Integration (`gpui-client/`)

- **Core events & commands** (`crates/decibell-core/src/api/p2p_transfer.rs`, `events.rs`):
  - Commands: `p2p_transfer_send`, `p2p_transfer_accept`, `p2p_transfer_decline`, `p2p_transfer_pause`, `p2p_transfer_resume`, `p2p_transfer_cancel`, `p2p_transfer_list`, `p2p_transfer_set_speed_limits`.
  - Events: `p2p_transfer_update` (4 Hz while active + immediate on state change), `p2p_transfer_removed`.
- **Model** (`decibell-model/src/live/transfers.rs` + `actions/p2p_transfer.rs`):
  - Tracks P2P transfers (incoming offers, active/paused/finished downloads & uploads) alongside community attachment transfers so the title-bar progress ring, badge dot, taskbar progress, and quit guard automatically cover both!
- **Transfers Panel** (`decibell-chat-content/src/transfers/view.rs`):
  - Pending incoming P2P offers appear pinned at the top of the **Downloads** tab (with sender, filename/folder count, size, E2EE Verified badge, **Accept**, **Save as…**, and **Decline**).
  - Active/paused/done P2P downloads and uploads render in the **Downloads** / **Uploads** tabs with a subtle `P2P` + path (`LAN` / `Direct`) chip, live speed/ETA, Pause/Resume/Cancel, Open (with risky-file confirmation), and Show in folder.
- **Incoming Offer Banner/Modal**:
  - When a new P2P offer arrives, an interactive incoming-offer notification appears (and pops a toast / highlights the Transfers button) so the recipient can accept or decline without hunting for it.
- **Entry Points**:
  - **DM header**: "Send file (P2P)" icon button beside Call (enabled when peer is online; opens file picker).
  - **DM drag-and-drop**: Dropping files or folders onto a DM opens a quick confirm/send directly via P2P.
  - **User context menu**: "Send file…" row on any online user (DM, Friends, community members, voice rosters).
