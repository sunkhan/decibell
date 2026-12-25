# Community Server-Side Clipping & Clips Gallery

Status: design 2026-12-25. Spans wire protocol (`proto/messages.proto`), community server
(`src/community/`), shared core (`crates/decibell-core/`), and native desktop client
(`gpui-client/`). Extends `2026-12-24-stream-clipping-design.md`.

## Goals & Owner Decisions (2026-12-25)

Offload rolling replay buffering from users' PCs to the community server with **zero client
RAM overhead** and **zero gameplay egress bandwidth**, while keeping voice/stream traffic
strictly **MLS end-to-end encrypted**:

1. **Zero-Knowledge Server DVR (default: RAM)**:
   - Community server buffers raw MLS-encrypted UDP datagrams (`VIDEO_SEALED`, `FEC`,
     `STREAM_AUDIO_SEALED`, `AUDIO_SEALED`) on a dedicated background thread (`ClipDvrManager`)
     so the Boost.Asio `io_context` thread never blocks.
   - Configurable in **Server Settings → Clips** (`MANAGE_SERVER`):
     - Mode: `Off` / **`RAM` (default)** / `Disk`
     - **Max clippable streams** (custom settable limit, default `4`, `0` = unlimited)
     - Max duration (`15..=60 s`, default `60 s`)
     - Rolling DVR cap (`MiB`), stored clips cap (`MiB`), and private/gallery retention days.
2. **Go Live `"Allow clipping"` toggle (default ON) & Stream Limit Notice**:
   - `StartStreamRequest.allow_clipping` (default ON in Go Live UI). When OFF, the server
     does not buffer the stream or consume a clippable-stream slot.
   - When ON and active clippable streams already equal `max_clippable_streams`, the stream
     starts normally with `VideoStreamInfo.clippable = false` and the server pushes
     `STREAM_CLIP_LIMIT_NOTIFY` so the streamer gets a clear toast notification.
3. **Strict Voice Privacy Opt-Out**:
   - `JoinVoiceRequest.clip_opt_out` and `VoiceStateNotify.clip_opt_out` carry the user's
     `"Allow my voice in other people's clips"` setting (inverted).
   - Server **never writes** opted-out users' `AUDIO_SEALED` packets into the DVR ring and
     immediately purges any already-buffered packets when toggled off mid-session.
   - Client-side `FLAG_NO_CLIP` (`0x10`) inside the E2EE sealed audio payload remains checked
     on decryption as cryptographic defense-in-depth.
4. **Permissions (64-bit bits `33..=35`)**:
   - `PERM_CREATE_CLIP` (`1 << 33`, default ON on `@everyone`): freeze a clip from a
     clippable stream in the user's current voice channel.
   - `PERM_VIEW_CLIPS_GALLERY` (`1 << 34`, default ON on `@everyone`): browse, watch, and
     download published clips in the community's **Server Clips** gallery.
   - `PERM_MANAGE_CLIPS` (`1 << 35`, default OFF on `@everyone`): delete other users'
     published gallery clips **and** delete other users' unshared private clips (metadata-only
     listing — no thumbnail, no download, no keys; content stays strictly E2EE).
5. **Two-Tab Server Clips UI + Moderator Unshared Tab (Option A)**:
   - **My Clips** (private encrypted `.dcdvr` drafts owned by `clipped_by_uid`): instant
     thumbnail snapshot, `Clipped by` + `Stream` tags, click to lazy-download → decrypt using
     self-escrowed `sealed_keys` → open the existing **Clip Trimmer & Per-Speaker Audio Mixer**.
     From the Trimmer: **Download to PC** (Single/Dual/3-Track), **Share to Channel** (single
     mixed track), or **Publish to Server Clips** (uploads finalized single-track MP4 to the
     shared gallery with title, `Clipped by`, and `Stream` tags).
   - **Server Clips** (shared gallery, `VIEW_CLIPS_GALLERY`): card grid of published clips
     watchable inline by everyone in the server.
   - **Manage Private Clips** (`MANAGE_CLIPS` only): metadata-only list of other members'
     unshared private clips with Delete (audited).
6. **Client Settings → Local Clipping**:
   - Existing client-side clipping settings tab renamed to **Local Clipping** (off by default).
   - In a community voice channel with server clipping available, the **Save clip** hotkey and
     dock button use **Server Clipping** automatically (zero client RAM, zero gameplay egress),
     falling back to **Local Clipping** (if enabled) for P2P DM calls or servers without DVR.

## Wire Contract Additions (`proto/messages.proto`)

- `Permission` 64-bit bits:
  - `PERM_CREATE_CLIP        = 1ull << 33` (8589934592)
  - `PERM_VIEW_CLIPS_GALLERY = 1ull << 34` (17179869184)
  - `PERM_MANAGE_CLIPS       = 1ull << 35` (34359738368)
- Additive fields on existing messages:
  - `JoinVoiceRequest.clip_opt_out = 3`
  - `VoiceStateNotify.clip_opt_out = 3`
  - `StartStreamRequest.allow_clipping = 14`
  - `VideoStreamInfo.clippable = 15`
  - `StorageInfoResponse.clips_bytes = 15`, `clips_count = 16`
- New `Packet.Type` & `oneof payload` entries (`245..=256`):
  - `CLIP_CONFIG_UPDATE_REQ/RES/UPDATED` (`245..=247`)
  - `CLIP_CREATE_REQ/RES` (`248..=249`)
  - `CLIP_LIST_REQ/RES` (`250..=251`)
  - `CLIP_DELETE_REQ/RES/DELETED` (`252..=254`)
  - `CLIP_GALLERY_UPSERT` (`255`)
  - `STREAM_CLIP_LIMIT_NOTIFY` (`256`)
- HTTPS Port 8085 endpoints (`src/community/attachment_http.cpp`):
  - `GET /clips/<id>` (private: owner only; published: `VIEW_CLIPS_GALLERY`; Range supported)
  - `GET /clips/<id>/thumbnail` (private: owner only; published: `VIEW_CLIPS_GALLERY`)
  - `POST /clips/publish/init`, `PATCH /clips/publish/<id>`, `POST /clips/publish/<id>/complete`,
    `POST /clips/publish/<id>/thumbnail` (resumable chunked MP4 upload to Server Clips gallery)
