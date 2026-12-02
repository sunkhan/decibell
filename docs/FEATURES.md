# Decibell feature catalogue

> **2026-12-02: the owner abandoned the Electron client; the native client (`gpui-client/` over the shared
> core `crates/decibell-core/`) is the client.** From this revision the catalogue describes the native client.
> Rows revised on 2026-12-02 (§7 voice view, audio processing, input modes; §8 watching; §9 Appearance and
> Audio; every row marked *native only*, which Electron never had) cite the native paths (`G/`, `K/` below)
> and keep one clause on what Electron did. Rows not yet revised still describe the behaviour both clients
> share and cite `electron-client/` paths (`R/`, `M/`, `N/`).

Everything a user can do in Decibell as of **0.9.4 (2026-11-06)**, grouped by area, with the
rules that matter and where each piece lives. Use it as the parity checklist for any new client
(the GPUI exploration included) and as the map from a feature to its design record.

- **How it works on the wire**: `ARCHITECTURE.md`.
- **Why each piece is the way it is**: the design records in `docs/superpowers/specs/` (named per row
  below) and the running feature log `docs/reviews/2026-08-23-community-server-review.md`, which has
  one entry per shipped feature or fix, newest at the bottom.
- **Owner decisions that must not be "fixed"**: CLAUDE.md, "Standing decisions".

Path shorthand: `R/` = `electron-client/src/`, `M/` = `electron-client/electron/main/`,
`N/` = `electron-client/native/src/`, `C/` = `src/community/`, `Z/` = `src/server/` (central).
Since the core split (2026-11-26), `N/` paths under `net/`, `media/`, `e2ee/`, `hotkeys/`, and
`N/config.rs`, `N/presence.rs`, `N/system_idle.rs`, `N/state.rs`, `N/events.rs` live in
`crates/decibell-core/src/` (same relative path); `N/commands/` and `N/lib.rs` stay in the addon.
Native client: `G/` = `gpui-client/crates/`, `K/` = `crates/decibell-core/src/` (the shared core).
"Live test pending" marks features built and covered by tests but not yet exercised by real users on
real networks / hardware (see HANDOFF §7 for the full list).

---

## 1. Accounts, sign-in and devices (central)

| Feature | Behaviour | Where |
|---|---|---|
| Register | Username + email + password (bcrypt on central's CPU pool). Sign-ups are rate-limited per address. | `R/features/auth/`, `N/commands/auth.rs`, `Z/auth_manager.cpp` |
| Sign in | Password sign-in returns a 24 h **session token** (Ed25519 JWT, `sub` = name, `uid`, `sid` = device) and a 30-day **resume token** (central-only audience). Failed sign-ins are limited per account *and* per address (account-wide cap 100). | `N/net/central.rs`, `Z/abuse_limits.hpp` |
| Stay signed in | The client saves the password sealed under the OS keychain key (Electron `safeStorage`) and signs in automatically (`LoginRequest.automatic`) — only on a device the account still has. A dropped connection resumes with the resume token, never the password. | `N/config.rs`, `M/e2eeLocalKey.ts`; spec `2026-10-15-central-hardening-design.md` |
| Several devices | Up to 8 installs online together (random `device_id` per install). Same id → replaces its own older connection. Over 8 → refused (`device_limit`), never evicts. What one device does reaches the others (status, DMs, read state, friends, memberships, profile). | spec `2026-10-18-multi-device-design.md` |
| Device list | Settings → Devices: OS name, app version, address, last activity; sign out one device or all others. A signed-out device is closed, refused on resume, and dropped by communities via central's heartbeat (`revoked`). New typed sign-ins notify the other devices. Devices unused for 90 days are forgotten. | `R/features/settings/tabs/DevicesTab.tsx`, `N/commands/devices.rs`; spec `2026-10-19-devices-and-password-design.md` |
| Change password | Confirmed with the current one; signs out every other device; this one keeps a fresh resume token. | `R/features/settings/ChangePasswordModal.tsx` |
| Change username | Settings → Account, password-confirmed, two a day. The old name stays reserved for the account (and still signs it in) for 14 days. Everything keys on the uid, so nothing breaks; a live rename reaches communities as `SESSION_TOKEN_UPDATE` without reconnecting. | `R/features/settings/RenameUsernameModal.tsx`; spec `2026-10-15-uid-identity-design.md` |
| Log out | Asks central to forget this device, stops voice / stream / call, clears the saved sign-in. | `N/commands/devices.rs::forget_this_device` |
| Certificate pinning | Central is trust-on-first-use; communities are pinned to the fingerprint central reports. A mismatch opens a re-trust dialog instead of connecting. | `N/net/pins.rs`, `N/net/tls.rs`, `R/components/CertMismatchModal.tsx` |

## 2. People: profiles, presence, friends

| Feature | Behaviour | Where |
|---|---|---|
| Profile picture | Upload / change / remove through the shared **picture editor** (pan, zoom to fill, theme veil, EXIF-safe crop). Avatars are fetched 6 at a time and cached (≤ 400 off-screen). Colours hash the uid; the letter is the current name's. | `R/components/pictureEditor/`, `R/stores/avatarStore.ts`; spec `2026-10-28-picture-editor-design.md` |
| Profile popup / screen | Anchored popout (identity, live stream, roles, quick DM); its avatar opens the full profile (Profile tab + Privacy tab: safety number, fingerprint, pin state, key-change notice). | `R/features/dm/UserProfilePopup.tsx`, `R/features/profile/` |
| Status | Online / Away / Do Not Disturb / Invisible, owned by central and saved on the account. Invisible is airtight (shown as offline everywhere, including community rosters and call invites). DND only silences the call ring / taskbar flash. | `R/features/presence/`; spec `2026-10-11-user-status-design.md` |
| Auto-away | Per device: after a threshold (default 10 min) without input or talking in voice, plus lock / sleep. The account shows Away only while *every* device is idle. Linux Wayland idle comes from native `ext-idle-notify` / Mutter. | `R/features/presence/useAutoAway.ts`, `N/system_idle.rs` |
| Custom status message | Emoji + up to 128 characters, optional clear-after; visible only while you are visible. | spec `2026-10-12-status-messages-design.md` |
| Presence delivery | Subscription-based: the client tells central which users it is showing; central pushes changes (and avatars / renames / key changes) only to watchers. | `R/features/presence/presenceInterest.ts` |
| Friends | Add by name, accept / reject, remove, block / unblock (unblock = remove); Friends home screen with online / pending / blocked; at most 1000 pending requests. | `R/features/friends/`, `N/commands/friends.rs` |
| Server nicknames | Per community; shown at every name inside that server (`useDisplayName`). Change your own (CHANGE_NICKNAME) or others' (MANAGE_NICKNAMES). | `R/hooks/useDisplayName.ts` |

## 3. Direct messages and calls (central)

| Feature | Behaviour | Where |
|---|---|---|
| Persistent DMs | History paged from central; conversation list with last-message preview and unread count; read state synced across your devices (`DM_READ_SYNC`). | `R/features/dm/`, `R/stores/dmStore.ts`; spec `2026-05-14-persistent-dms-design.md` |
| Send / edit / delete / reply | Own messages only; optimistic faded bubble until central echoes it (`nonce`). | `N/commands/dm.rs` |
| Friends-only DMs | Privacy setting saved on the account, so the gate answers the same whether you are online or not. | `R/features/settings/tabs/PrivacyTab.tsx` |
| End-to-end encryption | When both people have set it up: static X25519 identities, per-message HKDF + AES-256-GCM, passphrase backup on central, trust-on-first-use pins + safety numbers. A pinned peer is never downgraded to plaintext. | `N/e2ee/`, `R/features/e2ee/`; spec `2026-09-03-e2ee-dms-design.md` |
| Unread-DM tiles | Unread conversations appear as tiles at the top of the server bar. | `R/features/servers/ServerBar.tsx` |
| Voice calls | Peer-to-peer over the native UDP engine (STUN + hole punch, AES-256-GCM sealed, keys signed by the E2EE identity; fail closed). Rings every device of the callee; the first answer takes the call. 45 s ring timeout. A call and a voice channel are mutually exclusive. | `R/features/call/`, `N/commands/call.rs`, `N/media/{media_socket,call_crypto,stun,punch}.rs`; specs `2026-08-28-p2p-dm-calls-design.md`, `2026-09-03-authenticated-p2p-calls-design.md` |
| Screen share in calls | Same stream engine as voice channels, announced over central (no thumbnails). The call stage uses the voice view's design: tiles, focus, theater, fullscreen; per-peer local mute + volume. | `R/features/call/CallStage*`; live test pending |

## 4. Communities (community server)

| Feature | Behaviour | Where |
|---|---|---|
| Self-hosting | One C++ process per community: TLS chat on 8082, UDP relay on 8083/8084, attachment HTTPS on 8085, SQLite. Registers with central by heartbeat. | `C/`, `ARCHITECTURE.md` §1 |
| Joining | By invite link / code (resolved by central to host:port) or from the public directory (Browse) when the server is publicly listed. | `R/features/servers/ServerBrowseView.tsx`, `DeepLinkJoinModal.tsx` |
| Memberships | Central keeps your memberships; the client reconnects to every community at sign-in (auto-rejoin) and when another device joins one (`MEMBERSHIP_ADDED`). | spec `2026-05-14-auto-rejoin-communities-design.md` |
| Server bar | 64 px bar of server tiles with pictures (hover-reveal), unread DM tiles, Home. | `R/features/servers/ServerBar.tsx` |
| Server picture | Through the picture editor; distributed by central (`SERVER_PICTURE_CHANGED`). | spec `2026-05-15-custom-server-pictures-design.md` |
| Invites | Create (expiry, max uses), list, revoke; **personal invites** for one user (single use, DM'd by "Invite friends"); links are code-only `decibell://invite/<CODE>` and render as invite cards in chat (name, picture, members, Join). | `R/features/servers/InviteModal.tsx`, `InviteFriendsModal.tsx`, `inviteLink.ts`, `R/features/chat/InviteEmbed.tsx`; spec `2026-10-14-welcome-banner-actions-design.md` |
| Welcome banner | An empty text channel offers Invite friends and Manage channel (the topic is edited in channel settings). | `R/features/chat/WelcomeState.tsx` |
| Leave | Leave the community; the owner can't (transfer ownership first). | `R/components/LeaveServerConfirmModal.tsx` |
| Server settings | Overview (name, description, public listing), Members (server-side search, roles, kick / ban / timeout), Roles (create, colours with RGB picker, hierarchy by drag, permissions, members with counts), Bans (unban), Audit Log (server-side search + action filters), Storage (host disk, this server's footprint, minimum free space). Saves settle on the server's echo; unsaved edits hold the window (shake). | `R/features/servers/ServerSettingsModal.tsx`, `R/features/servers/tabs/` |
| Transfer ownership | Owner only; the picker searches the whole membership on the server. | `R/features/servers/tabs/OverviewTab.tsx` |
| Moderation | Kick, ban (reason, optional expiry, optional purge of recent messages), unban, timeout, server mute / deafen, move between voice channels, disconnect from voice, slowmode, audit log of every action. | `C/main.cpp`, spec `2026-08-22-server-management-moderation-design.md` |
| Member list | Right-hand roster grouped Online / Offline by the community's view (connected and not invisible), paged and windowed (only rows near the viewport are drawn), live deltas. | `R/features/members/`; spec `2026-10-18-roster-paging-design.md` |

## 5. Channels, roles and permissions

| Feature | Behaviour | Where |
|---|---|---|
| Channel types | Text, voice, categories. Create, rename, delete, drag to reorder (channels and categories). | `R/features/channels/` |
| Channel settings | One settings window per channel: overview (name, topic, slowmode, voice bitrate), retention per kind (text / image / video / document / audio, in days), permissions (overwrites; only the bits that apply to the channel type), delete and wipe (plain confirm). | `R/features/servers/ChannelSettingsModal.tsx`, `channelSettings/` |
| Topics | One line ≤ 1024 bytes in the channel header; never encrypted (the settings say so). | `R/features/servers/channelTopic.ts` |
| Encrypted text channels | Chosen at creation, fixed for the channel's life, default off. Epoch keys escrowed to members; attachments sealed client-side; search uses filters only. | `N/e2ee/channel_keys.rs`; spec `2026-09-04-encrypted-text-channels-design.md` |
| Retention | A periodic sweep deletes old messages and attachment blobs per channel setting; purged attachments leave a "cleaned up after N days" tombstone. | `C/db.cpp` |
| Roles | Discord-style: ordered hierarchy, colours, per-role permission bits, "members with this role can manage each other" (nicknames + voice moderation only). Up to 250 roles, 500 channels. | spec `2026-10-09-permissions-v3-design.md` |
| Permission bits | Administrator, manage server / channels / roles / messages / invites / nicknames, kick, ban, moderate (timeout), view audit log, view channel, read history, send messages, attach files, embed links, create invite, change nickname, connect, speak, stream, mute / deafen / move members. Exact bits: `PERM_*` in `proto/messages.proto`. | `C/authz.hpp`, `R/features/servers/permissions.ts` |
| Channel overwrites | Per-role and per-member allow / deny per channel. | spec `2026-08-22-permissions-v2-design.md` |
| Category sync | Opt-in per category ("Channels follow this category's permissions"); dropping a channel into a syncing category asks Sync / Keep / Cancel; only an explicit sync changes what a channel allows. | spec `2026-10-09-permissions-v3-design.md` |

## 6. Text chat

| Feature | Behaviour | Where |
|---|---|---|
| Message list | Real-DOM sliding window (no virtualisation), day dividers, grouped runs, faded pending bubbles, jump to message / to present, scroll position kept per channel. | `R/features/chat/RealMessageList.tsx`; spec `2026-08-25-real-dom-message-list-plan.md` |
| Formatting | `**bold**`, `*italic*`, `__underline__`, `~~strike~~`, inline code, fenced code blocks with highlighting (27 grammars), `$TeX$` math (KaTeX), autolinked URLs; a live preview while composing formatted text; a code / math composer panel. | `R/features/chat/richText.ts`, `CodeBlock.tsx`, `MathTex.tsx`, `RichComposer.tsx` |
| Emoji | Twemoji picker with search and an info popover; native emoji rendered as twemoji. | `R/features/chat/EmojiPicker.tsx`, `R/components/emoji/` |
| GIFs | GIFs tab in the picker searching KLIPY (or GIPHY) from the main process; a sent GIF is just its https URL. Content filter `low` unless "Unfiltered GIF search" is on. | `R/features/chat/GifPicker.tsx`, `M/gifs.ts` |
| Link previews | Unfurled by the client's main process (OpenGraph / Twitter / oEmbed, image size probe, private-network guard), behind the Privacy toggle "Show link previews". A message that is only a media link hides the URL. | `M/linkPreview.ts`, `R/features/chat/LinkEmbeds.tsx` |
| Attachments | Images, video, audio, documents; pick, drag-and-drop or paste; resumable chunked upload over HTTPS; thumbnails (320 / 640 / 1280) and a ThumbHash placeholder made by the uploader; per-server size cap (default 100 MiB); the server refuses uploads that would eat its free-space headroom. Inline media capped at 550 × 350 (GIFs 440 × 280). | `R/features/chat/uploadAttachment.ts`, `AttachmentList.tsx`, `C/attachment_http.cpp` |
| Media playback | Inline video and audio players that survive scrolling and channel switches (persistent layers); a download button beside media. | `R/features/chat/PersistentVideoLayer.tsx`, `PersistentAudioLayer.tsx` |
| Image viewer | Themed stage with fly-in / fly-out, real-pixel zoom with a minimap, gallery of the clicked message's images, Copy image, Save. | `R/features/chat/imageViewer/`, `ImageViewer.tsx` |
| Transfers panel | Title-bar downloads manager (pause / resume over Range, encrypted files included, show in folder) and uploads tab (pause, go to message, taskbar progress, quit guard). Speed caps in Settings → Network. | `R/features/transfers/`, `M/downloads.ts`, `M/downloadPacer.ts`; spec `2026-10-04-transfers-panel-design.md` |
| Edit / delete | Edit your own messages; delete your own, or anyone's with Manage Messages. "(edited)" marker. | spec `2026-05-15-message-deletion-design.md` |
| Replies | Reply to a message (spine line, embedded preview, click the name for the profile, the line to jump). | `R/features/chat/ReplyPreview.tsx` |
| Send pacing | Sends are paced to the server's 10-burst / 3-per-s bucket, so a burst is delayed, never dropped; a refused message is withdrawn and its text goes back into the box. | `R/features/chat/sendPacing.ts` |
| Slowmode | A pill + countdown in the composer for members it applies to; the send is held with the text kept. | `R/features/chat/slowmode.ts`, `SlowmodeIndicator.tsx` |
| Drafts | One draft per channel / DM, kept while you browse. | `R/stores/draftsStore.ts` |
| Message search | Header search box with chips (from, in, has: file / image / video / audio / document / link, before / after, sort newest / oldest / relevance, "inside words"), results panel in the member list's place (floats over chat below 1024 px), Jump. Runs on the community server (FTS5); covers every readable channel; encrypted channels get filters only. Nothing about a search is stored on the device. | `R/features/search/`, `C/search.cpp`; spec `2026-10-14-message-search-design.md` |
| Time format | 12- / 24-hour clock or follow the system (Settings → Appearance). | `R/lib/timeFormat.ts` |

## 7. Voice channels

| Feature | Behaviour | Where |
|---|---|---|
| Join / leave / switch | Click a voice channel; a switch shows you in the new one at once (optimistic roster, then the server's). Join / leave sounds. | `R/features/voice/`, `N/commands/voice.rs` |
| Sidebar rosters | Every voice channel shows who is in it (with LIVE and speaking state), per server, even when you are not in voice. Drag a member onto another channel to move them (MOVE_MEMBERS). | `R/features/channels/` |
| Voice view | One grid of equal 16:9 tiles: live streams first, then people (avatar-tinted, status chip, speaking outline). The grid fits the stage: two tiles side by side whenever both fit at 200 px, three in one row while each stays ≥ 300 px, otherwise balanced rows with the widest tile (200–560 px). Past the size floor people collapse into "+N more" and a hidden speaker swaps in after 0.6 s of talking (one swap per 3 s). Streams take the slots first: from the code, streams past the grid's capacity get no tile, and when streams fill it no person does (the "+N more" tile counts people only). A focused stream covers the whole stage (no filmstrip). Floating dock: mute, deafen, Spatial Audio (7.13), share / stop sharing, stream sound while sharing with audio, Stop watching while a stream is focused, Disconnect. Electron (and this client before 2026-12-02): streams large above a people strip, and a filmstrip of the other streams and people under a focused stream. | `G/decibell-voice/src/{pane,layout,tiles,dock}.rs`; spec `2026-10-04-voice-view-redesign.md` |
| Audio processing | Opus at the channel's bitrate (≤ 320 kbps) with in-band FEC whose loss estimate follows the loss seen; echo cancellation (AEC3) whose reference is the whole system's output, captured from the output device (PipeWire on Linux, WASAPI loopback on Windows; Decibell's own mix while that starts or if it fails), with a second, cascaded stage when voice and another output (the separate stream output, or the OS default) are different devices; noise suppression Off, **Standard** (RNNoise) or **Enhanced** (DeepFilterNet3, native only); automatic gain control; soft-clip mixer; adaptive jitter buffer with packet-loss concealment. A profile without these settings starts with echo cancellation on, Standard and gain control on; a saved value is kept. Music / Studio Mode bypasses all three (7.12). Electron 0.9.4: one noise-suppression switch (RNNoise), echo cancellation and noise suppression off by default, Decibell's own output as the echo reference. | `K/media/pipeline.rs`, `capture_chain.rs`, `aec_loopback.rs`, `codec.rs`, `jitter.rs`, `K/config.rs` |
| Input modes | Voice activity or push to talk (release delay 0–1000 ms); push to mute. Voice activity either decides by itself ("Automatically determine input sensitivity", on by default, native only: the gate opens on the noise suppressor's speech probability measured against an adaptive noise floor, so clicks and bumps stay out) or by a manual threshold (−60 … 0 dB, the bar's left end Off, −50 dB until one is set). Studio Mode always uses the manual threshold. Push-to-talk sounds: 7.16. Electron: the manual threshold only. | `K/media/voice_gate.rs`, `K/media/capture_chain.rs` (`TxGate`), `G/decibell-settings/src/tabs/audio.rs` |
| Devices | Input / output pickers, "Default" follows the OS default device, hot-plug handled, optional separate output device for stream audio, stereo stream audio. | `N/media/audio_device.rs`, `default_device_watch.rs` |
| Per-user controls | Local mute and volume per person (right-click). | `R/features/voice/` |
| Self / server state | Mute / deafen yourself; moderators server-mute / deafen, move or disconnect you (`VOICE_FORCE_NOTIFY`). Server-mute stops talking but not stream audio (by decision). | `C/main.cpp` |
| Encryption | Every voice channel session is an MLS group (OpenMLS); no keys → no voice; plaintext media is ignored. | `N/e2ee/group.rs`, `N/media/frame_crypto.rs`; spec `2026-09-03-mls-voice-channel-encryption-design.md` |
| Connection stats | Ping and packet-loss history for the session (popover from the user panel). | `R/features/voice/ConnectionStatsPopover.tsx`, `R/stores/voiceStatsStore.ts` |
| Global hotkeys | Toggle mute / deafen, push to talk, push to mute, leave voice / hang up, answer / decline a call. Bound keys only (GlobalShortcuts portal on Wayland, exact grabs on X11, `GetAsyncKeyState` on the bound keys on Windows, accelerators on macOS); `decibell --hotkey=<action>` for window managers. | `N/hotkeys/`, `M/hotkeys.ts`, `R/features/hotkeys/`; spec `2026-10-10-global-hotkeys-design.md` |
| Music / Studio Mode | *Native only.* A switch in Settings → Audio → Voice Processing, off by default, applied at once in a session. Sends the mic as stereo 48 kHz Opus (music mode, complexity 10, no DTX) at the channel's bitrate, each packet flagged stereo (`FLAG_STEREO` 0x08). Bypasses echo cancellation, noise suppression, gain control, the 80 Hz high-pass and automatic sensitivity (the manual threshold or push to talk still gate it); keeps Input Volume, a safety limiter and the clipping and "You're muted" detectors. Every listener on this client hears a stereo sender in stereo without turning anything on (and positioned, if they use spatial audio); an older client ignores the flag and its mono Opus decoder folds the sound to mono. While on: a STUDIO badge on the user panel's voice row; the processing controls and the auto-sensitivity switch are drawn dimmed (that switch reads off). The setting's text says to use headphones. | `G/decibell-settings/src/tabs/audio.rs`, `G/decibell-shell/src/user_panel.rs`, `K/media/capture_chain.rs` (`StereoCaptureChain`), `K/media/codec.rs` (`new_studio`), `K/media/pipeline.rs` |
| Spatial audio | *Native only.* Off by default: a switch in Settings → Audio, or the switch on the Spatial Audio popover, which opens from the dock's and the user panel's Spatial Audio buttons in a voice channel or call. The popover is a 280 px stage: you in the middle facing FRONT, everyone else in the session a node you drag (speaking rings; the hovered or dragged person's direction and distance below, e.g. "45° Right · 60%"); a double click puts one person back, Reset (shown once anyone present has a saved position) puts everyone back. Without a saved position people sit on an arc in front of you. Each person's voice (not stream audio, not interface sounds) gets binaural cues: up to 0.65 ms delay between the ears, a level difference, far-ear and behind-you filtering, quieter with distance (to about 0.46 at the edge); a move glides over ~26 ms. The profile keeps the switch and every moved person's position by uid, for any later session. Meant for headphones. | `G/decibell-voice/src/spatial.rs`, `G/decibell-model/src/actions/voice.rs`, `K/media/spatial.rs`, `K/config.rs` (`spatial_positions_by_uid`) |
| "You're muted" | *Native only.* Talking while self-muted (not deafened): once the core hears sustained speech (≥ 80 ms within 120 ms above −36 dBFS after an 80 Hz high-pass, so clicks and bumps don't count), a "You're muted" bubble pops over the user panel's mute button, and over the fullscreen stream bar's while that bar shows. It stays 3 s, then not again for 60 s; unmuting, deafening or leaving clears it and the wait. A click on it unmutes. The user panel leaves it out in a channel where you lack Speak (the fullscreen bar doesn't check). | `G/decibell-shell/src/user_panel.rs` (`muted_speech_bubble`), `G/decibell-voice/src/focus.rs`, `K/media/capture_chain.rs` (`MutedSpeechDetector`) |
| Clipping indicator | *Native only.* In Settings → Audio while the meter runs (the mic test, or a voice session): when three or more samples of a 20 ms frame reach full scale after Input Volume, the meter turns red and a red Clipping badge shows (its tooltip: lower Input Volume or the mic's gain), held 1.5 s. Nothing is measured while muted. Shown nowhere else. | `G/decibell-settings/src/tabs/audio.rs`, `K/media/capture_chain.rs` (`ClipDetector`) |
| Push-to-talk sounds | *Native only.* "Push-to-talk & push-to-mute sounds" in Settings → Audio, on by default: a 34 ms rising chirp when push to talk is pressed and a falling one at its release (in push-to-talk mode only); push to mute the other way round (falling at the press, rising at the release). Only in a live voice channel or call, and not while muted or deafened; played as an interface sound. The release chirp plays at the key's release, not after the release delay. | `G/decibell-model/src/actions/hotkeys.rs`, `G/decibell-app/src/audio.rs` |
| Voice privacy code | *Native only.* Once a voice channel's MLS group is ready, the voice header's Encrypted badge's tooltip adds "Privacy code:" and 20 digits in four groups, derived from the group's current epoch, the same for everyone in it; a click on the badge copies it and toasts "Voice privacy code copied — Compare … with everyone in the channel." It changes with every epoch: each join and leave, and each member's periodic MLS update, every 15–17 minutes (staggered by uid) even when nobody comes or goes. The periodic update is shown nowhere else (the tooltip's epoch number moves). DM calls have no MLS group and no code. | `G/decibell-voice/src/pane.rs` (`encryption_badge`), `K/e2ee/group.rs` (`voice_privacy_code`, `SELF_UPDATE_INTERVAL`) |

## 8. Screen sharing (streams)

| Feature | Behaviour | Where |
|---|---|---|
| Go Live | Source picker (OS dialog on Linux / macOS, our grid on Windows), presets **Smooth** (1080p60), **Sharp** (full res 30), **Slides** (full res 5 fps, encoded for detail), **Data saver** (720p30), and Advanced (resolution incl. "Source", frame rate 5 / 15 / 30 / 60 / 120, bitrate, codec). Options panel beside the dialog on wide windows. | `R/features/voice/CaptureSourcePicker.tsx`, `goLive/` |
| Capture + encode | **Windows** (default): WGC (Win11) or DXGI Desktop Duplication with GPU cursor compositing (Win10), D3D11 video processor, FFmpeg NVENC / AMF / Quick Sync. **Linux** (when a hardware encoder probes): xdg-desktop-portal + PipeWire (SHM) into a static FFmpeg NVENC, or VAAPI on AMD / Intel. The probe test-encodes each backend and a start falls through them in order (`2026-11-26-encoders-every-vendor-design.md`; VAAPI and Quick Sync await a test on their hardware). **Fallback, and macOS**: Chromium `getDisplayMedia` + WebCodecs `VideoEncoder` in the renderer (the software SVT-AV1 encoder in the core is for the GPUI client, whose FFmpeg has it). Codecs: H.264, HEVC, AV1 (by probe and settings). | `N/media/capture_*.rs`, `encoder*.rs`, `R/features/voice/streaming/StreamCapture.ts` |
| Stream audio | Share audio by app: Selected apps / All except / All apps, changeable while live. Linux: PipeWire tap; Windows: per-process WASAPI loopback mixer; not on macOS. Never captures Decibell's own output. | `N/media/capture_audio_{pipewire,wasapi}.rs`; spec `2026-09-02-multi-app-audio-picker-design.md` |
| Watching | Watch, Switch (stop the others, watch this one), Watch too (several streams at once). A watched stream plays in its grid tile and a click focuses it: the stream fills the stage, with LIVE, the streamer and the quality at top left, stats, fullscreen and Stop watching at top right, and the stream volume at bottom right (one volume for every watched stream: the core has one stream gain); the overlays go 2.5 s after the pointer rests; a click on the video goes back to the grid. Fullscreen has its own bar at the bottom: mute (with the "You're muted" bubble), deafen, volume, Stop watching, exit; Escape or a double click leaves it. A right click on a watched tile, or on a focused stream outside fullscreen (a call's too), opens a menu: Mute stream, the stream volume with Reset, "Duck when others speak" with its amount (8.10), Stop watching. Stop watching is also in the dock while a stream is focused. Viewer counts on the tiles; theater is the call stage's only (3.7). Before 2026-12-02 (and in Electron) a watched tile offered Focus / Stop on hover and there was no stream menu. | `G/decibell-voice/src/{focus,tiles,menus,dock}.rs`, `calls.rs` |
| Mini-player | Pop-out player that follows you around the app (resizable, flick to a corner, click to return). One persistent player is reparented between the full view, the grid tile and the mini-player, never re-created. | `R/features/voice/StreamPipManager.tsx`, `streamPipHost.ts`, `MiniStreamPlayer.tsx` |
| Thumbnails | 960 px JPEG previews at start, +2 s, then every 15 s; shown to people not watching (plaintext by decision). | `N/media/thumb_encode.rs` |
| Take stream with me | Optional (Settings → Codecs): switching voice channels on the same server keeps the share going. | `R/features/settings/tabs/CodecsTab.tsx` |
| Encryption | Video sealed per frame and stream audio per packet under the channel's MLS keys; FEC / NACK unchanged. | `N/media/frame_crypto.rs` |
| Loss recovery | *Native only* (Electron 0.9.4's core sent no parity). The sender adds one XOR parity packet per group of up to five packets of a frame, so a viewer rebuilds one lost packet per group in place, with no freeze and no keyframe request. A frame's packets go out in bursts spread over 40 % of the frame interval above 20 fps (half of it at 20 fps and below), so 60 / 120 fps keyframes don't overflow queues on the way. A viewer keeps asking for a keyframe every 280 ms until one arrives (a lost request used to freeze the picture for about 3 s), and a keyframe request reaches the encoder thread directly. All a user can tell is fewer and shorter freezes on a lossy network. | `K/media/video_pipeline.rs`, `video_receiver.rs`, `video_packet.rs`, `K/media/mod.rs` |
| Stream ducking | *Native only.* Off by default: "Stream audio ducking" in Settings → Audio → Stream Audio, or "Duck when others speak" in a watched stream's right-click menu. While someone in the session you haven't muted is speaking (and you aren't deafened), watched streams' sound drops by the ducking amount (0–100 %, default 50 %) within about 60 ms, holds 0.5 s after the last speaker stops, then comes back over about 320 ms. | `K/media/pipeline.rs` (`StreamDucker`), `G/decibell-settings/src/tabs/audio.rs`, `G/decibell-voice/src/menus.rs` |

## 9. App, settings and shell

| Feature | Behaviour | Where |
|---|---|---|
| Settings → Account | Picture, username change, password change, log out. | `R/features/settings/tabs/AccountTab.tsx` |
| Settings → Devices | See §1. | `DevicesTab.tsx` |
| Settings → Appearance | Theme: **Pure Black** (default), **Pure Black (OLED)**, Nocturne, Matinee. The two Pure Black themes are native only: near-black surfaces, IBM Plex Sans (bundled as Decibell Plex), thinner icon strokes, flat server tiles (1 px border, a 2 px accent bar under the active one, no glow), an accent rail on the active channel, a guide line beside voice channels' members, One Dark code colours; the OLED one differs in its greys and shadows. A saved theme this client doesn't know (Graphite, Graphite Light and the three Console themes, removed 2026-12-02) opens as Pure Black. Text size, list density, time format. Buttons, fields, selects and settings rows change colour on hover at once (Electron fades them over 150 ms). Electron 0.9.4: Nocturne (default), Matinee, Graphite, Graphite Light, Console, Console Light, Console Split. | `G/decibell-theme/src/{lib,native}.rs`, `G/decibell-settings/src/tabs/appearance.rs`, `gpui-client/assets/fonts/static/` |
| Settings → Privacy | Show me as Away (auto-away threshold), friends-only DMs, link previews, unfiltered GIF search, anonymous crash reports (Sentry, opt-in banner on first run), encryption setup / passphrase. | `PrivacyTab.tsx` |
| Settings → Audio | **Devices**: input and output device ("Default" follows the system; a saved device that is unplugged shows "Not connected"); Input Volume and Output Volume, 0–200 % with Reset to 100 % (input is a gain before processing; output scales people's voices, not stream audio). **Input Mode**: voice activity / push to talk (the keys come from Keybinds; release delay), "Push-to-talk & push-to-mute sounds" (on). **Input Sensitivity**, in voice activity only: "Automatically determine input sensitivity" (on), the threshold bar with the live meter (manual: drag, −60 … 0 dB; automatic: the badge reads Auto, or Active while the gate is open), the Clipping badge (7.15), and outside voice Test mic and "Hear myself" (the test plays the processed mic back on the output device). **Voice Processing**: Music / Studio Mode (off), Spatial Audio (off), Echo Cancellation (on), Noise Suppression Off / Standard (RNNoise, the default) / Enhanced (DeepFilterNet3), Automatic Gain Control (on). **Stream Audio**: separate stream output device (and its device), stereo stream audio, stream audio ducking (off) with its amount (50 %). The values in brackets are what a profile without the setting starts with. Every control applies at once and is saved. Electron 0.9.4: devices, input mode, threshold, three processing switches, mic test, separate stream output, stereo. | `G/decibell-settings/src/tabs/audio.rs`, `mic_test.rs` |
| Settings → Keybinds | Global hotkey recorder with per-platform notes. | `KeybindsTab.tsx` |
| Settings → Network | Attachment upload / download speed limits. | `NetworkTab.tsx` |
| Settings → Codecs | AV1 / HEVC use, refresh codec capabilities, take stream with me. | `CodecsTab.tsx` |
| Settings → About | Version and update status / check. | `AboutTab.tsx` |
| Settings windows | One shared frame; below 1024 px the sidebar folds to an icon rail; app minimum 800 × 600. | `R/components/SettingsWindow.tsx` |
| Auto-update | electron-updater against GitHub releases. | `M/update.ts` |
| Deep links | `decibell://invite/<CODE>` opens the join dialog. | `M/index.ts`, `R/features/servers/DeepLinkJoinModal.tsx` |
| Taskbar flash | On an incoming call when the window isn't focused (not in DND). | `M/window.ts` |
| Crash reports | Sentry, opt-in, DSN baked into release builds. | `M/sentry.ts`, `R/lib/sentry.ts` |
| Toasts | Every feature's notices: compact cards centred 158 px below the window's top edge, the newest at the bottom, each with a round badge in its severity's colour (✓ success, ✕ error, ! warning, i info) and an outline of that colour. A toast with a body or an action has a close button and its action link; a title-only one closes on a click anywhere on it. Each goes after 5 s unless its sender sets another time; the same toast (severity, title and body) isn't shown twice at once. Electron (and this client before 2026-12-02): cards up to 448 px wide, 24 px from the top, each with a close button. | `G/decibell-ui/src/toast.rs` |

## 10. Not built (yet)

Common chat-app features Decibell does **not** have today, so a new client shouldn't look for them on
the wire: message reactions, typing indicators, @mentions and mention notifications, pinned messages,
threads, per-channel unread markers / read state (DMs have unread counts; channels don't), desktop
notifications for messages, webcam video, server emoji / stickers, voice messages, message forwarding.
Codec renegotiation mid-stream exists in the proto (`UPDATE_CAPABILITIES_REQ`,
`STREAM_CODEC_CHANGED_NOTIFY`, `STREAM_WATCHER_NOTIFY`) but the client never sends or acts on it.
DM attachments are planned as end-to-end encrypted blobs in object storage (central stores no file bytes).
