# Decibell docs index

Start with the living documents; the dated ones below record how each feature was designed and are
not updated after it ships (later changes are in the running feature log).

| Living document | What it is |
|---|---|
| `../CLAUDE.md` | Working rules, verification bar, the owner's standing decisions |
| `../ARCHITECTURE.md` | System reference: servers, tokens, wire protocol per feature, encryption, UDP media plane, client layers, reusing the native crate |
| `FEATURES.md` | Every user-visible feature, where it lives, which design record covers it, and what isn't built |
| `../gpui-client/HANDOFF.md` | The native GPUI client: build notes, gotchas, open items |
| `../gpui-client/PACKAGING.md` | Packaging, CI, AUR (`decibell-native-bin`) |
| `reviews/2026-08-23-community-server-review.md` | The **running feature log**: one entry per shipped feature or fix since 2026-08-23, with rationale |

## Design records (`superpowers/specs/`)

Status: **live** = describes shipped behaviour (details may have moved on; the feature log has the
deltas); **partly** = some of it shipped; **history** = superseded or never built.

| Record | Status |
|---|---|
| `2026-03-13 … 2026-03-23-tauri-rebuild-phase{1..5}-design.md` | history: the Tauri rebuild; its Rust networking / voice / video work carried into `electron-client/native/` |
| `2026-03-28-windows-screen-capture-design.md` | partly: Tauri-era Windows capture; WGC + DXGI live on in `native/media/capture_{wgc,dxgi}.rs` |
| `2026-03-29-stream-audio-sharing-design.md` | live (updated 2026-09-02 for the multi-app picker) |
| `2026-04-10-voice-pipeline-quality-fix-design.md`, `2026-04-11-voice-scaling-fix-design.md` | live in spirit: the voice pipeline has been reworked since (HANDOFF §5.14, the feature log) |
| `2026-04-27-video-codec-negotiation-design.md` | partly: capabilities ride `JOIN_VOICE_REQ` and the streamer picks a codec; mid-stream renegotiation (Plan C) was never wired |
| `2026-04-28-windows-d3d11-zero-copy-design.md` | live (Windows D3D11 pipeline) |
| `2026-05-12-custom-profile-pictures-design.md` | live (editor replaced 2026-10-28: picture editor) |
| `2026-05-12-windows-native-ffmpeg-encoder-design.md` | live (QSV dropped from the probe, then built: `2026-11-26-encoders-every-vendor-design.md`) |
| `2026-05-14-auto-rejoin-communities-design.md` | live |
| `2026-05-14-live-stream-indicators-design.md` | live |
| `2026-05-14-persistent-dms-design.md` | live (conversation list later moved to a trigger-kept table, review B11) |
| `2026-05-15-custom-server-pictures-design.md` | live |
| `2026-05-15-linux-native-ffmpeg-encoder-design.md` | live: the PipeWire SHM → NVENC path; the DMA-BUF zero-copy part was closed and its encoder side deleted 2026-11-26 |
| `2026-05-15-message-deletion-design.md` | live |
| `2026-05-16-electron-auto-update-design.md` | live |
| `2026-05-17-sentry-error-monitoring-design.md` | live |
| `2026-08-17-roles-permissions-design.md` | live, extended by v2 and v3 |
| `2026-08-22-permissions-v2-design.md` | live, extended by v3 |
| `2026-08-22-server-management-moderation-design.md` | live |
| `2026-08-22-theme-a-asymmetric-jwt-cert-pinning-design.md` | live (Ed25519 tokens, community secret, cert pinning) |
| `2026-08-25-real-dom-message-list-plan.md` | live: the message list's invariants + the Virtuoso postmortem |
| `2026-08-28-p2p-dm-calls-design.md` | live (two-machine live test pending) |
| `2026-09-02-multi-app-audio-picker-design.md` | live |
| `2026-09-03-authenticated-p2p-calls-design.md` | live |
| `2026-09-03-e2ee-dms-design.md` | live |
| `2026-09-03-mls-voice-channel-encryption-design.md` | live |
| `2026-09-04-encrypted-text-channels-design.md` | live (since 2026-10-14 chosen at creation, no toggle) |
| `2026-10-04-transfers-panel-design.md` | live |
| `2026-10-04-voice-view-redesign.md` | live |
| `2026-10-09-permissions-v3-design.md` | live |
| `2026-10-10-global-hotkeys-design.md` | live |
| `2026-10-11-user-status-design.md` | live |
| `2026-10-12-status-messages-design.md` | live |
| `2026-10-14-message-search-design.md` | live |
| `2026-10-14-uid-identity-audit.md` | history: the audit that led to the uid design |
| `2026-10-14-welcome-banner-actions-design.md` | live (the banner's Edit topic button was later dropped; topics are edited in channel settings) |
| `2026-10-15-central-hardening-design.md` | live |
| `2026-10-15-central-scaling-design.md` | live |
| `2026-10-15-uid-identity-design.md` | live (all five stages) |
| `2026-10-18-multi-device-design.md` | live |
| `2026-10-18-roster-paging-design.md` | live |
| `2026-10-19-devices-and-password-design.md` | live |
| `2026-10-28-picture-editor-design.md` | live |
| `2026-11-07-qt-native-client-design.md` | set aside for GPUI (owner, 2026-11-26); its targets (§3), core split (§6), threads (§7) and replacement table (§10) still hold: the native Qt 6 Quick + Rust client (core split, zero-copy video, theming, spike plan, Electron baseline) |
| `2026-11-26-gpui-native-client-design.md` | in progress on the `gpui-client` branch: the native GPUI client (decision, what carries over from the Qt design, targets, architecture, order of work) |
| `2026-11-26-encoders-every-vendor-design.md` | live for NVENC and software SVT-AV1 (measured); VAAPI, Quick Sync and the Windows side are written and await a test on their hardware (§8): encoder backends, the probe that encodes, fallthrough, per-backend settings with sources |
| `2026-12-13-remote-game-takeover-design.md` | design: native-only remote game takeover (KB+mouse + multi-viewer virtual gamepads, voice channels & P2P DM calls, E2EE UDP input) |
| `2026-12-21-mobile-native-clients-design.md` | design + plan (`superpowers/plans/2026-12-21-mobile-native-clients.md`): native iOS (SwiftUI) + Android (Jetpack Compose) clients over shared Rust (`UniFFI`), V1 push notifications (APNs/PushKit, FCM, UnifiedPush) with zero-knowledge E2EE decryption, hardware stream decode (`VideoToolbox` / `MediaCodec`) |
| `2026-12-24-stream-clipping-design.md` | live: native-only zero-re-encode instant replay clipping (own + focused stream buffers, `FLAG_NO_CLIP` privacy opt-out, 1/2/3-track MP4 muxer, global hotkey, Trimmer & per-speaker audio mixer) |
| `2026-12-25-server-side-clipping-design.md` | live: zero-knowledge E2EE community server DVR clipping, Clips Gallery (My Clips + Server Clips + Moderator private cleanup), `PERM_CREATE_CLIP` / `PERM_VIEW_CLIPS_GALLERY` / `PERM_MANAGE_CLIPS`, Go Live "Allow clipping" + stream limit |
| `2026-12-23-crisp-text-444-design.md` | design: Crisp Text 4:4:4 full-color streaming (replaces Slides preset with Crisp 4:4:4 HEVC RExt, Advanced 4:4:4 toggle, zero-GPUI-patch full-res chroma rendering, selector isolation) |

`superpowers/plans/` holds the step-by-step implementation plans (historical 2026-03 … 2026-05 plans and active mobile plan). The `2026-04-02-dmabuf-zero-copy-capture.md` plan describes the Linux path that was closed.

## Reviews (`reviews/`)

| Review | Status |
|---|---|
| `2026-06-11-client-code-review.md` | history |
| `2026-07-27-frontend-review.md` | open thread: the attachment scroll glitch (its header is a hand-off for it) |
| `2026-08-15-streaming-review.md` | history |
| `2026-08-21-community-server-review.md` | history: the findings behind fix batches 13–19 and permissions v2 / v3; superseded by the running log |
| `2026-08-23-community-server-review.md` | **the running feature log** (see above) |
| `2026-10-17-pre-1.0-review.md` | §1 all fixed (2026-10-18); §2–§6 not started |
| `2026-11-07-qt-client-spike-report.md` | the Qt client spike's Windows half, measured against Electron; the owner chose GPUI instead (2026-11-26), the measurements and tools stay in use |
