# Streams and the update check: implementation notes (a11, a12, a24 (9))

Written 2026-12-05 against `gpui-client` at `0836a57e`, by reading the code only (nothing was built or run).
Paths are from the repository root. "The core" is `crates/decibell-core`; "the client" is `gpui-client/`.

---

## a11 (part 1). Loss-recovery parity inside the chosen bitrate

**Decided.** The bitrate chosen in Go Live is the total the stream sends; the picture gets what is left
after the loss-recovery parity. HANDOFF §6 (a) (`gpui-client/HANDOFF.md:1769-1771`): "The number chosen in
Go Live is the total sent: the picture gets what is left after parity (about 83 %)." CLAUDE.md's short
form: "the bitrate chosen in Go Live is the total sent, loss-recovery parity included".

**Today.**

- **The parity ratio is fixed**, not adaptive. `FEC_GROUP_SIZE = 5` (`crates/decibell-core/src/media/video_packet.rs:27`).
  `VideoSender::send_wire` (`crates/decibell-core/src/media/video_pipeline.rs:375-480`) cuts the frame
  (sealed first in a community channel, `video_pipeline.rs:343-369`) into chunks of `UDP_MAX_PAYLOAD` = 1200
  bytes (`video_packet.rs:19`), and for any frame of 2 chunks or more (`video_pipeline.rs:388-395`) sends one
  XOR parity datagram after every group of up to 5 chunks (`video_pipeline.rs:460-476`). A parity datagram
  is always the full 1243 bytes (`video_packet.rs:370-378`), even for a short group. So the parity share of
  a frame of N chunks is ceil(N/5)/N of its datagrams: 0 for a 1-chunk frame, 50 % for 2 chunks, 20 % for
  any multiple of 5. It does not depend on loss. The audit's D-14 (`gpui-client/docs/audit2-d.md:179`).
- **The encoder's bitrate is the chosen number, unchanged**, on every backend:
  - The model passes Go Live's value: `gpui-client/crates/decibell-model/src/actions/voice.rs:1263`
    (`video_bitrate_kbps: st.video_bitrate_kbps`) into `StartScreenShareArgs` (`crates/decibell-core/src/api/streaming.rs:34`).
  - `start_screen_share` hands it to `VideoEngine::start_windows` (`api/streaming.rs:266-277`, the argument at
    `:273`) and `VideoEngine::start_linux` (`api/streaming.rs:355-368`, at `:363`), and announces it in
    `StartStreamReq.target_bitrate_kbps` (`api/streaming.rs:103`; nothing in `src/community/` reads that field).
  - **Linux** (NVENC, VAAPI, software SVT-AV1): `VideoEngine::start_linux` (`crates/decibell-core/src/media/mod.rs:1358-1427`)
    puts it in `LinuxEncoderThreadConfig.bitrate_kbps` (`mod.rs:1411`, field at `encoder_thread_linux.rs:152`),
    which becomes `EncoderConfig.bitrate_kbps` (`encoder_thread_linux.rs:169-181`, struct at
    `encoder_linux.rs:571-584`). `H264Encoder::open` reads it for every Linux backend: software through
    `encoder_software::software_context` (`encoder_linux.rs:712-726`; `encoder_software.rs:41`, `:58-59`, `:74`),
    NVENC and VAAPI through `set_bit_rate` / `set_max_bit_rate` (`encoder_linux.rs:736-737`) and their rate
    buffers (NVENC `rate_buffer_bits`, `encoder_linux.rs:795-796`; VAAPI `vbv_bits`, `encoder_linux.rs:808-809`).
  - **Windows** (NVENC, AMF, Quick Sync, software): `VideoEngine::start_windows` (`mod.rs:1123-1177`) →
    `start_windows_on` → `EncoderThreadConfig.bitrate_kbps` (`mod.rs:1281`, field at `encoder_thread.rs:92`) →
    `StreamEncoder::open` (`encoder_thread.rs:139-147`; `encoder.rs:792-798`) → hardware `Encoder::open`
    (`encoder.rs:118-126`, bit rate at `:317-318`, rate buffer at `:343`) or `SoftwarePath::open`
    (`encoder.rs:698-708`). The in-thread fallthrough to software reopens with the same value
    (`encoder_thread.rs:408`).
- **Mid-stream bitrate changes: none in the native client.** The only code is Windows'
  `Encoder::maybe_adjust_bitrate` (`encoder.rs:629-666`), called once a second with `0.0`
  (`encoder_thread.rs:473-475`): it asks for +10 % and is clamped to `configured_bitrate_kbps`, so it never
  changes anything. Linux has no equivalent. `move_stream_to_channel` (`api/streaming.rs:673-760`) re-points
  the sender and re-announces; it does not touch the encoder.
- **What the user sees of the bitrate**: Go Live's slider and its label (`gpui-client/crates/decibell-voice/src/go_live.rs:1430-1443`,
  `:1490-1496`, range `BITRATE_MIN` 1000 to `BITRATE_MAX` 30000 at `:43-44`), the Advanced summary line
  (`go_live.rs:1337-1343`) and the presets' "Custom: …" note (`go_live.rs:1182-1193`), all formatted by
  `format_bitrate` (`gpui-client/crates/decibell-model/src/live/voice/go_live.rs:336-342`). The presets'
  bitrates are `step_bitrate` (`go_live.rs` in the model, `:271-278`): 3000 / 6000 / 10000 kbps, and 6000 /
  12000 / 20000 for "Source". The focused stream's stats overlay (`gpui-client/crates/decibell-voice/src/focus.rs:464-505`)
  shows codec, resolution, input and decode fps, queue, dropped, decode path and (own stream) encoder: **no
  bitrate row**. `StreamRates::kbit_per_s` (`gpui-client/crates/decibell-video/src/stats.rs:434`, `:452`)
  exists (bytes of reassembled frames, i.e. the picture alone) but is not shown. The encoder threads log
  the value: `encoder_thread_linux.rs:619-634` (debug) and `encoder_thread.rs:458-476` (`target={}kbps`).

**Change.**

1. The encoder's target becomes the picture's share of the chosen total:
   `picture_kbps = max(1, floor(total_kbps × FEC_GROUP_SIZE / (FEC_GROUP_SIZE + 1)))`, i.e. 5/6 of the
   total, rounded down to a whole kbps. Expressed through `FEC_GROUP_SIZE` so a later change of the group
   size carries through. Every backend gets it, Linux and Windows, hardware and software, including the
   Windows in-thread fallthrough to software. Exact values a test can check:

   | Chosen (total) | 1000 | 3000 | 6000 | 10000 | 12000 | 20000 | 30000 |
   |---|---|---|---|---|---|---|---|
   | Encoder target | 833 | 2500 | 5000 | 8333 | 10000 | 16666 | 25000 |

2. Rounding: floor, never above the total. The codec's minimum: no new floor is needed. Go Live's slider
   cannot go under 1000 kbps (833 for the encoder), far above any encoder's minimum; a hand-edited
   `config.json` may hold any value from 1 to 199999 (`StreamSettings::of`, model `go_live.rs:179-182`) and
   reaches the encoder today unchanged; the rule only makes it smaller, and `max(1, …)` keeps it non-zero.
3. Packet headers stay outside the budget, as they are today: 45 bytes a video datagram (3.75 % of a full
   chunk), 43 a parity datagram, plus IP / UDP. The decision is about parity.
4. Frames whose chunk count is not a multiple of 5 carry a larger parity share (see Today). With the flat 5/6
   rule the average wire rate of the presets lands within about 3 % of the chosen total (worked from their
   average frame size: Smooth 10000 kbps at 60 fps → ~10060 kbps of payload; Data saver 3000 at 30 → ~3080),
   higher only at the bottom of the slider at high frame rates (1000 kbps at 60 fps: frames of ~1.7 KB are
   2 chunks + 1 parity, ~1400 kbps). See Open points.
5. Everything the user sees keeps showing the **chosen total**: the slider, its label, the summary and the
   "Custom" note, the `StartStreamReq` announcement (`api/streaming.rs:103`, `:731`). The overlay keeps having
   no bitrate row. If a bitrate row is ever added, it should be labelled as the picture's (that is what
   `kbit_per_s` measures). The logs say both: "picture 8333 kbps of 10000".
6. No mid-stream change exists, so nothing else to adapt; if `maybe_adjust_bitrate` is ever wired up, its
   ceiling (`configured_bitrate_kbps`) is the picture target and stays inside the total.
7. NACK resends (part 2) come on top of the total, capped (see part 2).

**Where and how.**

1. `crates/decibell-core/src/media/video_pipeline.rs`: add next to `send_wire`
   ```rust
   /// What the encoder gets of a stream's chosen bitrate: the total less the share one parity
   /// datagram per FEC_GROUP_SIZE takes (5/6). Headers stay outside, as before (a11, D-14).
   pub fn picture_bitrate_kbps(total_kbps: u32) -> u32 {
       let g = FEC_GROUP_SIZE as u64;
       ((total_kbps as u64 * g / (g + 1)) as u32).max(1)
   }
   ```
   (`FEC_GROUP_SIZE` is already imported there, `video_pipeline.rs:18-20`.)
2. `crates/decibell-core/src/media/mod.rs`, `VideoEngine::start_linux` (`mod.rs:1358-1427`): before
   building `LinuxEncoderThreadConfig`, `let picture_kbps = video_pipeline::picture_bitrate_kbps(bitrate_kbps);`,
   log `"[video-linux] {bitrate_kbps} kbps chosen: the picture gets {picture_kbps}"`, and pass `picture_kbps`
   as `bitrate_kbps` at `mod.rs:1411`. Rename the function parameter to `total_kbps` so the two can't be
   confused. Add to the doc comment of `LinuxEncoderThreadConfig::bitrate_kbps` (`encoder_thread_linux.rs:152`)
   and `EncoderConfig::bitrate_kbps` (`encoder_linux.rs:576`): "the encoder's target: the picture's share of
   the chosen total (`video_pipeline::picture_bitrate_kbps`)".
3. Same in `VideoEngine::start_windows` (`mod.rs:1123-1177`): compute once at the top, pass `picture_kbps`
   down through `start_windows_on` (its parameter at `mod.rs:1191`) into `EncoderThreadConfig` (`mod.rs:1281`).
   Doc the field at `encoder_thread.rs:92` the same way. The fallthrough at `encoder_thread.rs:408` reads
   `cfg.bitrate_kbps` and so needs nothing more.
4. Logs: `encoder_thread_linux.rs:619-627` and `encoder_thread.rs:459-465` print `cfg.bitrate_kbps`; reword
   them to "picture {} kbps" so a reader of a log doesn't take it for the chosen value.
5. `api/streaming.rs` needs no change for part 1 (it keeps announcing the chosen total). Part 2 adds one line
   there (`set_total_bitrate`).
6. Go Live's bitrate hint (`go_live.rs:1496`, "Higher looks better in motion and needs a faster upload.") can
   now say what the number is. Proposed: "All the stream sends, loss protection included. Higher looks better
   in motion and needs a faster upload." (Open point.) The Data saver blurb "a third of Smooth's bandwidth"
   (model `go_live.rs:328`) stays true: both are totals.

**Tests.**

- Existing that must still pass unchanged: the core's `pace_plan_covers_high_fps_keyframes_and_slow_streams`,
  `high_fps_paced_keyframe_stays_bounded_within_frame_budget`, `sender_fec_recovers_single_packet_loss_per_group_end_to_end`
  (`video_pipeline.rs:727-868`); the encoder tests in `encoder_thread_linux.rs` (they build configs with
  explicit `bitrate_kbps`, `:721`, `:806`, `:933`, `:1001`: they test the encoder thread, below the new rule);
  self-tests `voice-golive-nvenc`, `voice-golive-software`, `encoder-software`.
- New core unit test in `video_pipeline.rs` `mod tests`: `the_picture_gets_five_sixths_of_the_chosen_total`:
  the table above; `picture_bitrate_kbps(1) == 1`; never above the total for 1..=200_000.
- New core unit test (Linux, beside `encoder_thread_linux.rs`'s tests, or a small seam): that
  `start_linux`'s config carries `picture_bitrate_kbps(total)`. If `start_linux` is too heavy to call in a unit
  test (it opens a portal), put the conversion in a tiny `fn encoder_config_kbps(total) -> u32` used by both
  starts and test that, and say so in the test's comment.
- Self-test measurement: extend `voice-golive-nvenc`'s measurement mode (`gpui-client/crates/decibell-voice/src/selftests/golive_hw.rs:19-24`,
  `describe` at `:94-115`) to print the bytes sent a second, split into picture and parity. That needs two
  counters in `crates/decibell-core/src/media/stream_counters.rs` (relaxed `AtomicU64`s like the others at
  `:11-23`, fields in `StreamCounters` `:26-51`, `snapshot`, and `since` in `golive_hw.rs:75-92`):
  `wire_bytes` (every datagram `send_wire` sends, headers included) and `parity_bytes`, added once per frame at
  the end of `send_wire` (`video_pipeline.rs:478`, beside `stream_counters::sent`). Then run
  `DECIBELL_GOLIVE_MEASURE=10000` and `=20000` and record in HANDOFF §4 that the payload sent is about the
  chosen number.
- Windows: `gpui-client/tools/win-check.sh` must stay green (the Windows encoder thread changes).
- No audio is touched: no sample-exact test or listening test applies.

**Documents.**

- `docs/FEATURES.md:148` (Go Live): add "The video bitrate is all the stream sends: the picture gets about
  five sixths of it, the parity the rest (*native only*)."
- `docs/FEATURES.md:156` (Loss recovery): say the parity is inside the chosen bitrate (and part 2's text).
- `gpui-client/PARITY.md:166` (8.9): drop "parity inside the bitrate" from **Missing**, add the new test names.
- `gpui-client/HANDOFF.md` §4 "Screen share encode" (`:1325-1362`): a line that the tables were taken at the
  encoder's bitrate before a11, and the new measurement-mode numbers. §6 (a) a11 (`:1769-1771`): mark built,
  with the commit.

**Traps.**

- Every backend must get the same rule: Linux has one config path for NVENC, VAAPI and software
  (`EncoderConfig`), Windows another (`EncoderThreadConfig`) with a fallthrough inside the thread. Converting
  in one but not the other gives a Windows stream 20 % more than a Linux one.
- Don't convert twice (in `api/streaming.rs` and again in `start_*`). Convert at exactly one level; these notes
  put it in `start_linux` / `start_windows`, which is where the encoder is fed.
- The rate buffers (`rate_buffer_bits`, `vbv_bits`) are computed from the value the encoder gets, so they
  shrink with it; that is intended (keyframe bursts shrink too). Don't keep them at the total.
- The bench (`encoder_bench.rs`, `quality_bench`) sets encoder bitrates directly and stays as it is; its
  numbers in HANDOFF §4 are encoder bitrates.
- The Electron addon is not kept building (CLAUDE.md); nothing to do there.
- No wire change: `StartStreamReq` keeps its meaning (the chosen value).
- Resources: one integer division at stream start; nothing on a hot path.

**Open points.**

1. **Flat 5/6, or fitted to the frame size.** Recommended: flat 5/6 (the owner's "about 83 %", predictable,
   within ~3 % at every preset). The alternative computes, from the average frame (`total / fps`), the largest
   picture whose chunks plus parity fit; it is more exact for mid sizes but has a cliff at the one-chunk
   boundary (1000 kbps at 60 fps would give the picture only 576 kbps, because a 2-chunk frame doubles).
2. **Headers.** Recommended: outside the budget (as decided: parity only). Counting them would make the
   picture ~80 % instead of ~83 %.
3. **Go Live's bitrate hint wording** (step 6). Recommended as written; or leave the hint unchanged.

**Size.** Small: one function, two call sites, logs, two counters and docs.

---

## a11 (part 2). Senders serve NACKs

**Decided.** Senders keep recent packets and resend the ones a viewer NACKs; then d2, also under loss
(`gpui-client/HANDOFF.md:1769-1771`): "Senders keep recent packets and resend the ones a viewer NACKs. Then
d2, also under loss." No wire or server change.

**Today.**

- **The packet type exists on every side.** Core: `PACKET_TYPE_NACK = 3`, `NACK_MAX_ENTRIES = 64`
  (`crates/decibell-core/src/media/video_packet.rs:20`, `:24`), `UdpNackPacket` (`video_packet.rs:61-70`:
  type, `sender_id[32]`, `target_id[32]`, `frame_id u32`, `nack_count u16`, `missing_indices [u16; 64]`;
  packed, so offsets 0 / 1 / 33 / 65 / 69 / 71, 199 bytes in all), built by `UdpNackPacket::new` and
  `to_bytes` (`video_packet.rs:388-420`, which allocates a `Vec`). C++: `src/common/udp_packet.hpp:31`
  (`NACK = 3`), `:59-60` (`NACK_MAX_ENTRIES = 64`), `:87-94` (the struct, inside `#pragma pack(push, 1)` at
  `:25`). `ARCHITECTURE.md:518` documents the layout. Nothing in `proto/` is involved: the media plane is these
  packed structs.
- **The community relay routes NACKs to the streamer today.** `handle_media_datagram`
  (`src/community/main.cpp:7630-7656`): a NACK of 71 to 199 bytes whose `sender_id` is a signed-in session's
  UDP key is relayed, with `sender_id` zeroed ("never hand it to the streamer"), to the session of the uid in
  `target_id`, by `SessionManager::relay_nack` (`main.cpp:6545-6558`), which sends it to the **first** of that
  account's sessions that has a bound media endpoint. Unlike keyframe requests (`relay_keyframe_request`,
  `main.cpp:6508-6543`, 250 ms per streamer) there is **no rate limit**, and no check that the requester
  watches the target or is in its channel. A resent video datagram goes up like any other: the relay
  authenticates it by its `sender_id`, rewrites it to the uid and sends it to **every watcher** of that stream
  in the channel (`main.cpp:7658-7720`, `broadcast_to_watchers` at `main.cpp:6673-6694`). So this decision
  can be built without a server change.
- **DM calls**: no relay. The viewer's NACK goes straight to the peer over the sealed media socket
  (`MediaSocket::send`, `crates/decibell-core/src/media/media_socket.rs:369-384`, which seals every inner
  datagram with a fresh counter, `:192-212`), and its `sender_id` is not zeroed.
- **When a viewer sends one.** The video receive thread (`run_video_recv_thread`, `mod.rs:729-888`) runs a
  maintenance pass every `MAINTENANCE_EVERY` = 25 ms while a frame is in flight (`mod.rs:755`, `:810-828`,
  wake-up computed at `:833-840`): `VideoReceiver::check_missing` (`video_receiver.rs:908-977`) returns NACKs,
  one `UdpNackPacket` per `NackRequest` is sent (`mod.rs:811-817`, counted by `stream_counters::nack_sent`). A
  missing fragment is NACKed only once its frame has been in reassembly for more than `nack_timeout` = 40 ms
  (`video_receiver.rs:706`, gate at `:924`), and only if it lies below the newest fragment received or the
  frame has had no fragment for 40 ms (`:925-929`); each index is NACKed at most `max_nack_retries` = 2 times
  (`:709`), 40 ms apart (`:939-945`), after which a keyframe is asked for (`want_pli`, `:940`).
- **Why none were seen.** `check_missing` first runs `expire_pending` (`video_receiver.rs:915`,
  `:620-642`): a completed frame held for its missing predecessor is given up after `DELIVERY_HOLD` = 25 ms
  (`video_receiver.rs:34-39`, whose comment says "Sender NACK retransmission is not used"), and the give-up
  prunes the predecessor's assembly (`prune_obsolete_assemblies`, `:602-614`) and asks for a keyframe. At 60 fps
  the successor completes ~17 ms after the lossy frame started and is given up 25 ms later (~42 ms); at 120 fps
  at ~33 ms; on a 25 ms pass cadence the frame is almost always pruned before it is 40 ms old, so no NACK goes
  out (HANDOFF §4, `gpui-client/HANDOFF.md:1397-1400`: 0 NACKs in a clean 10 s and in 20 s at 2 % loss, 18
  keyframe requests). At 30 fps and below the give-up comes later (≥ 58 ms at 30 fps), so a NACK can go out
  there (not measured).
- **The streamer ignores them.** `VideoRecvPath::on_datagram` (`crates/decibell-core/src/media/video_recv.rs:84-110`)
  knows VIDEO / VIDEO_SEALED, FEC, KEYFRAME_REQUEST and PING; a NACK falls through to `Control::None`. The
  sender keeps nothing: `send_wire` builds each datagram in a stack `UdpVideoPacket` (`video_pipeline.rs:445-458`)
  and drops it. (`ARCHITECTURE.md:531-533` says "the sender keeps recent frames for NACK retransmission": not
  true today.)
- **What a viewer does with a late duplicate today.** A fragment of a frame the delivery cursor passed is
  dropped (`video_receiver.rs:776-787`, keyframes by `keyframe_is_obsolete`, `:473-487`); one of a frame
  still in reassembly overwrites its slot without counting twice (`FrameAssembly::insert`, `:200-217`). **But a
  fragment of a frame that completed and waits in `pending_delivery` starts a new assembly** (the cursor check
  doesn't catch it and `frames_in_progress` no longer has it, `:809-819`): with NACKs served, that ghost would be
  NACKed for every other index. The same happens to a delta's fragment while the chain waits for a keyframe
  (`next_delivery` is `None`, the cursor check is skipped).
- **Interplay with parity and keyframes.** A single loss per group is rebuilt by parity with no NACK and no
  freeze (`try_fec_recovery`; test `sender_fec_recovers_single_packet_loss_per_group_end_to_end`,
  `video_pipeline.rs:772-868`). Keyframe requests are throttled per streamer at 280 ms in the viewer
  (`video_receiver.rs:710-715`, `:958-973`) and 250 ms in the relay. A keyframe request reaches the encoder
  thread directly (`trigger_active_keyframe`, `mod.rs:695-722`, `:855-864`).
- **Who receives on the streamer.** The streamer's own `decibell-video-recv` thread runs while it streams
  (`VideoEngine` holds a `VideoRecvDemand`, `crates/decibell-core/src/media/video_recv_host.rs:1-21`,
  `api/streaming.rs:163-165`); in a call it runs for the whole call. It already handles keyframe requests, so
  NACKs arrive on a thread that exists.
- **Which sender is active.** One per process: `VideoEngine::start` publishes it in `frame_sink_slot`
  (`mod.rs:1040-1044`, `video_pipeline.rs:546-549`, `:577-586`) and `stop` clears it only if it is still its own
  (`mod.rs:1494`, `clear_frame_sink_if`, `video_pipeline.rs:596-605`); `current_frame_sink` reads it but is
  `#[cfg(test)]` (`video_pipeline.rs:607-615`). Every path sends through `VideoSender::send_wire`: the native
  encoder threads (`send_frame_paced`), the renderer / headless path through `decibell-video-send`
  (`video_pipeline.rs:555-571`, which the headless streamer of the self-tests uses via `send_video_frame`,
  `api/streaming.rs:772`), and the inline fallback.

**Change.** Two halves: the sender serves NACKs, and the viewer sends them early enough to matter. Serving
alone changes nothing a user can see, because at 60 and 120 fps no NACK is sent today; the viewer half is part
of carrying out the decision (see Open points if the owner wants only the sender half).

*Sender.*

1. **History.** Each `VideoSender` keeps the video datagrams it sent (not the parity datagrams: a NACK names
   video packet indices; parity is never asked for) in a ring of fixed slots, each holding one whole inner
   datagram as it went on the wire (45-byte header + chunk, at most `VIDEO_HEADER_SIZE + UDP_MAX_PAYLOAD` =
   1245 bytes, `video_packet.rs:89`), with its `(frame_id, packet_index, len)`, how often it was resent and
   when last. Plus a ring of the last 64 frames: `frame_id`, the slot of chunk 0, chunk count, sent-at
   (`Instant`).
   - Capacity: the datagrams of 500 ms at the chosen total, `clamp(total_kbps × 1000 / 8 / 2 / 1200, 256, 2048)`
     slots (10000 kbps → 520 slots ≈ 0.65 MB; Go Live's maximum 30000 → 1562 ≈ 1.9 MB; never more than
     2048 × 1245 B ≈ 2.4 MiB). 500 ms covers a keyframe (bounded by the rate buffer, at most 400 ms of bitrate,
     `encode_util::vbv_bits`, `encode_util.rs:124-129`) plus the frames around it. 64 frame records cover
     500 ms at 120 fps.
   - Allocated once, on the stream's first frame, and freed with the sender. No allocation per frame or
     per packet afterwards, and **no extra copy**: the datagram is built directly in its slot (where today it is
     built in a stack struct) and sent from there.
   - Cleared on `retarget` (a stream carried into another channel): a datagram sealed under the old group's
     keys must never go out on the new socket.
2. **Serving a NACK** (on the streamer's video receive thread):
   - A NACK names one `frame_id` and up to 64 indices. A frame not among the history's frame records, or sent
     more than 500 ms ago, is not served. An index whose slot no longer holds `(frame_id, index)` (overwritten)
     is not served.
   - Each datagram is resent at most **2 times** in all, and not again within **20 ms** of its last resend
     (several viewers' NACKs for the same loss arrive together, indistinguishable since the relay zeroes
     `sender_id`, and the relay's broadcast of one resend already reaches all of them).
   - At most **24 datagrams per NACK** (`PACE_BURST`, `video_pipeline.rs:58`); the rest the viewer asks for again.
   - A **budget**: resends may use at most **10 % of the chosen total**, as a token bucket of bytes refilled at
     `total_kbps × 1000 / 8 / 10` per second and holding one second of that (at 10000 kbps: 125 KB/s, 125 KB
     ≈ 100 datagrams). Over budget a NACK is not served (the viewer then asks for a keyframe, as today). This is
     the only defence against a member flooding NACKs at a streamer (the relay has none) and against a very
     lossy viewer multiplying the stream.
   - The datagram is resent **byte for byte as it was first sent**: in a community channel the inner datagram is
     `VIDEO_SEALED` carrying a chunk of the frame sealed once under the MLS epoch key (the same bytes, so it opens
     exactly as the original would; a viewer keeps the previous epoch for 2 s, `PREVIOUS_EPOCH_GRACE`,
     `frame_crypto.rs:63`, far longer than the 500 ms window); in a DM call the inner datagram is plain `VIDEO`
     and `MediaSocket::send` seals it afresh with a new counter (a byte-identical outer datagram would be
     refused by the peer's replay window, `media_socket.rs:98-170`).
   - Resends are sent with no pacing (≤ 24 small datagrams) on the current route's socket (`route.load()`).
   - Counted: NACKs received, datagrams resent, datagrams refused (old / overwritten / over budget / too often).

*Viewer.*

3. **NACK a hole as soon as parity can't fill it.** Fragments go out in index order with the parity right after
   each group of 5 (`group_start` = multiples of 5 from 0, `video_pipeline.rs:428-476`). A missing index `i`
   whose group ends at `e = min(i / 5 × 5 + 4, total − 1)` is NACKed at the first maintenance pass where
   `highest_index > e` (the group's parity was sent before the newest fragment, and the hole is still there:
   two losses in the group, or a lost parity) — no 40 ms wait. The tail (indices at or above `highest_index`'s
   group) is NACKed as today only when the frame has been quiet for `nack_timeout` (40 ms, kept: a slow stream's
   paced bursts can be tens of ms apart, `pace_plan`, `video_pipeline.rs:80-107`).
4. **NACK only what can still be delivered**: a keyframe, or a delta while the chain is live
   (`next_delivery` is `Some(next)` and the frame is not before `next`). While the chain waits for a keyframe,
   deltas are not NACKed (they could never be decoded).
5. **Retry**: one more NACK of the same index after `NACK_RETRY` = 70 ms if still missing; after 2 NACKs it
   counts as lost and a keyframe is asked for (as today, `video_receiver.rs:939-940`).
6. **Hold for a NACKed predecessor**: a completed frame waiting for a predecessor is held up to `NACK_HOLD` =
   150 ms (instead of `DELIVERY_HOLD` = 25 ms) while a frame between the cursor and it is in reassembly with a
   NACK outstanding (retries not used up). With no such frame (the whole frame was lost: nothing to NACK, its
   size is unknown) or once its NACKs are used up, the 25 ms rule applies as today. On give-up: as today
   (prune, keyframe request, discontinuity).
7. **Late duplicates** (a resend arriving after FEC rebuilt the fragment, a resend that another viewer's NACK
   caused, a network duplicate): ignored without starting anything. New: a fragment or parity of a frame that is
   complete and waiting in `pending_delivery` is dropped (today it starts a ghost assembly). Fragments of frames
   the cursor passed, and of keyframes already delivered, are dropped as today.
8. **Split** a frame's missing list into NACK datagrams of at most 64 indices (today `UdpNackPacket::new`
   silently cuts at 64 while every index's retry was already counted).

Numbers a test can check: no NACK for a single loss in a group (parity rebuilds it); a NACK within one
maintenance pass (≤ 25 ms) of the hole becoming certain; a frame after a NACKed gap delivered when the resend
arrives, flagged without `discontinuity`, with no keyframe request; a datagram resent at most twice; resends
≤ 10 % of the total over any second plus one second's bucket; nothing older than 500 ms resent; zero
allocations per frame on the send path once warm.

**Where and how.**

1. `crates/decibell-core/src/media/video_packet.rs`:
   - `pub const VIDEO_DATAGRAM_MAX: usize = VIDEO_HEADER_SIZE + UDP_MAX_PAYLOAD;`
   - `pub fn write_video_datagram(out: &mut [u8; VIDEO_DATAGRAM_MAX], packet_type: u8, sender_id: &[u8; SENDER_ID_SIZE], frame_id: u32, packet_index: u16, total: u16, keyframe: bool, codec: u8, chunk: &[u8]) -> usize`
     writing the exact layout `UdpVideoPacket::wire_bytes` produces (offsets as in `VideoFragment::parse`,
     `video_packet.rs:108-127`: type 0, sender 1..33, frame 33..37 LE, index 37..39, total 39..41, size 41..43,
     keyframe 43, codec 44, payload 45..).
   - `pub struct NackFragment<'a> { pub frame_id: u32, pub indices: &'a [u8] }` (pairs of LE bytes) with
     `parse(buf)`: `None` under 71 bytes; count = `min(nack_count, 64, (len − 71) / 2)`; and an iterator over
     the indices. The relay's lower bound is 71 bytes, so a header-only NACK (count 0) must parse to nothing.
   - Optionally `UdpNackPacket::wire_bytes(&self) -> &[u8]` (like `UdpFecPacket::wire_bytes`, `:373-378`) so the
     viewer stops allocating a `Vec` per NACK.
2. `crates/decibell-core/src/media/video_pipeline.rs`:
   - A private `SendHistory` (slots `Box<[[u8; VIDEO_DATAGRAM_MAX]]>`, per-slot metadata, `next`, a
     `[FrameRecord; 64]` ring, the token bucket). Methods: `ensure(capacity)` (allocate once), `begin_frame(frame_id, chunks, now) -> first_slot`,
     `slot_for_write(...) -> &mut [u8; VIDEO_DATAGRAM_MAX]`, `lookup(frame_id, index, now) -> Option<usize>`,
     `clear()`.
   - `VideoSender` (`:38-53`) gains `history: Mutex<SendHistory>`, `total_kbps: AtomicU32` and
     `sender_id_wire: [u8; SENDER_ID_SIZE]` (filled once in `new`, `:277-290`, as `fill_id` does at
     `video_packet.rs:160-164`), and `pub fn set_total_bitrate(&self, kbps: u32)`.
   - `send_wire` (`:375-480`): at the frame's start, lock the history, `ensure` it (first frame only),
     `begin_frame`, unlock. For each chunk: `pace_next(datagram_idx)` **with no lock held** (it may sleep), then
     lock, write the datagram into its slot with `write_video_datagram` (replacing `UdpVideoPacket::new_with_codec`
     at `:445-453`), `route.socket.send(&slot[..n])`, unlock. Parity stays as it is (`:460-476`).
   - `retarget` (`:301-303`): also `self.history.lock().clear()`.
   - `pub(crate) fn resend(&self, frame_id: u32, indices: impl Iterator<Item = u16>) -> (u32, u32)`: lock;
     for each index: lookup, age, dedupe, per-datagram count, budget; copy the slot into a stack
     `[u8; VIDEO_DATAGRAM_MAX]`, send it on `self.route.load().socket`; stop at 24. Counts to `stream_counters`.
   - Make `current_frame_sink` (`:607-615`) non-test as `pub(crate) fn active_sender() -> Option<Arc<VideoSender>>`,
     and add `pub(crate) fn serve_nack(frame_id: u32, indices: &[u16])` that calls `active_sender()?.resend(...)`.
     (A NACK is rare, so the slot's short `Mutex` is fine here.)
3. `crates/decibell-core/src/media/video_recv.rs`: `Control` (`:30-37`) gains
   `Nack { frame_id: u32, count: u16, indices: [u16; NACK_MAX_ENTRIES] }` (`Copy`, 136 bytes, no allocation);
   `on_datagram` (`:84-110`) gets a branch for `PACKET_TYPE_NACK` using `NackFragment::parse`.
4. `crates/decibell-core/src/media/mod.rs`, `run_video_recv_thread`: in `on_control` (`:854-876`) handle
   `Control::Nack` by `video_pipeline::serve_nack(frame_id, &indices[..count as usize])` (with and without the
   impair seam, `:877-882`, both go through `on_control`). In the NACK sending loop (`:812-817`) send
   `for part in nack.missing.chunks(NACK_MAX_ENTRIES)`.
5. `crates/decibell-core/src/media/mod.rs`, `VideoEngine`: add `pub fn set_total_bitrate(&self, kbps)` passing
   to the sender; call it in `api/streaming.rs` right after `engine.set_frame_rate(args.fps)` (`:216`) with
   `args.video_bitrate_kbps` (every path: native, renderer / headless, call). Without a call the history uses
   512 slots.
6. `crates/decibell-core/src/media/video_receiver.rs`:
   - `process_fragment` (`:750-840`): after the cursor check (`:776-787`), `if sender.pending_delivery.contains_key(&frame_id) { return; }`.
     The same at the top of `process_fec` (`:852-870`) before `keep_early_fec`.
   - `check_missing` (`:908-977`): replace the `created_at > nack_timeout` gate (`:924`) and the tail rule
     (`:925-929`) by rules 3-5 above; skip deltas when `next_delivery` is `None` or the frame is before it; keep
     `nack_tracking` (`:430`) as `(last NACK time, count)`, retry spacing `NACK_RETRY` (70 ms) instead of
     `nack_timeout`.
   - `expire_pending` (`:620-642`): the hold for the first held frame is `NACK_HOLD` (150 ms) when some frame id in
     `[next_delivery, first_held)` has an assembly with a live NACK entry, else `DELIVERY_HOLD`. Update the
     comment at `:34-39`.
   - With the `media-impair` feature only: a counter `nack_filled` (a fragment arriving for an index this viewer
     NACKed, read in `insert`'s caller before `complete` clears `nack_tracking`, `:884`), in
     `crates/decibell-core/src/media/impair.rs` beside `note_fec_frame` (`ImpairStats` at `:23-42`).
7. `crates/decibell-core/src/media/stream_counters.rs`: `nacks_received`, `resent`, `resend_refused` (statics
   at `:11-23`, fields `:26-51`, `snapshot`), and `since` in `golive_hw.rs:75-92` and its `lossy.rs` reader.

**Tests.**

- Existing, must still pass: `sender_fec_recovers_single_packet_loss_per_group_end_to_end` (asserts 0 NACK / 0
  PLI when parity suffices: must stay so), `high_fps_paced_keyframe_stays_bounded_within_frame_budget`,
  `retarget_moves_socket_and_keys_together`, `late_teardown_never_clears_a_newer_sink`,
  `renderer_frames_go_out_on_the_sender_thread` (`video_pipeline.rs:715-1026`);
  `sealing_into_a_reused_buffer_is_byte_identical_to_the_old_routine`, `a_steady_sealed_stream_allocates_nothing_to_seal`,
  `a_120_fps_stream_is_paced_inside_its_frame_budget_on_a_real_socket` (`video_send_tests.rs:83`, `:105`, `:212`);
  `steady_state_allocates_nothing_with_the_pool` (`video_recv.rs:419-453`, which calls `check_missing` and
  asserts it returns nothing in a stream whose losses parity repairs); `missing_packet_detected`,
  `tail_of_a_frame_still_arriving_is_not_nacked`, `gap_behind_the_newest_fragment_is_nacked_but_not_the_tail`,
  `a_stalled_frame_nacks_its_tail`, `duplicate_fragments_do_not_double_count_or_corrupt`,
  `lost_pli_or_broken_recovery_idr_keeps_re_requesting_keyframe` (`video_receiver.rs:1210-1530`, `:1713`; the
  three NACK-timing tests will need their expectations updated to rules 3-5, and say so in the commit); the
  loss tests in `video_receiver_loss_tests.rs` and `video_recv_loss_tests.rs`; `nack_packet_stores_missing_indices`
  (`video_packet.rs:509-520`).
- New core unit tests (crate `decibell-core`, `cargo test --lib`):
  - `video_packet.rs`: `written_video_datagrams_match_the_struct` (random fields, against
    `UdpVideoPacket::new_with_codec(...).wire_bytes()`); `nack_fragment_reads_what_viewers_send_and_the_relay_relays`
    (199 bytes, 71 bytes → nothing, a lying count clamped, a zeroed sender).
  - `video_pipeline.rs` (or a new `nack_serve_tests.rs` beside `video_send_tests.rs`), on loopback sockets:
    `a_nacked_packet_is_resent_byte_for_byte` (plain and MLS-sealed: the resent datagrams equal the originals);
    `a_call_resend_is_sealed_afresh_and_opens` (two `MediaSocket::sealed` ends: the inner bytes are equal, the
    outer differ, the peer accepts it); `a_packet_is_resent_at_most_twice_and_not_twice_in_20_ms`;
    `resends_stay_inside_a_tenth_of_the_bitrate` (a flood of NACKs: bytes resent ≤ the bucket);
    `nothing_older_than_half_a_second_is_resent` (on the pacing's virtual clock, `video_pipeline.rs:184-274`,
    or with an injectable `now`); `retarget_forgets_what_was_sent_before` (a NACK for a pre-move frame sends
    nothing on either socket); `the_history_is_bounded_by_the_bitrate` (capacity at 1000, 10000, 30000 and
    100000 kbps); and extend `a_steady_sealed_stream_allocates_nothing_to_seal` (or a sibling) so a warm stream
    with the history allocates nothing per frame (`crate::test_alloc::allocations_on_this_thread`, `test_alloc.rs:42`).
  - `video_receiver.rs`: `a_hole_parity_cannot_fill_is_nacked_at_the_next_pass`; `a_single_loss_per_group_is_never_nacked`;
    `a_frame_waits_up_to_150_ms_for_its_nacked_predecessor`; `an_unanswered_nack_ends_in_one_keyframe_request`;
    `a_resend_for_a_held_or_delivered_frame_starts_nothing` (no assembly, no NACK, no keyframe request);
    `deltas_are_not_nacked_while_waiting_for_a_keyframe`; `more_than_64_missing_are_split`.
  - `video_recv_loss_tests.rs`: `a_lost_pair_in_a_group_is_repaired_by_a_resend` end to end: a `VideoSender`
    on loopback, two datagrams of one group dropped, the viewer's NACK fed to `serve_nack`, the resend fed back:
    the frame and the next ones delivered in order, no `discontinuity`, 0 keyframe requests; sealed and plain.
- Self-test `voice-watch-lossy` (`gpui-client/crates/decibell-voice/src/selftests/lossy.rs`): its streamer is the
  headless perf4, which sends through the same core `VideoSender` (`send_video_frame`), so it serves NACKs too.
  Add to the log line (`:84-96`) and ensure: NACK datagrams sent > 0 and `nack_filled` > 0; keep every existing
  check (`missing_reference == 0`, no decoder error, every 2 s window has pictures, > 30 pictures a second).
  Record the keyframe requests over the 20 s next to the 18 of HANDOFF §4 (expected: far fewer, since the local
  stack's round trip is near zero); don't hard-code a bound until it has been measured a few times.
- Self-tests `voice-watch`, `voice-stall`, `video-starve`, `video-stall` (PARITY 8.9) must still pass.
- **The owner, d2** (`gpui-client/HANDOFF.md:2066-2069`), after this lands: a 60 and a 120 fps share between two
  machines with `tc qdisc add dev <iface> root netem loss 2% reorder 1% duplicate 0.5%` on the **streamer's**
  machine (its egress: the stream and the resends), then on the viewer's (its egress is only the NACKs and
  keyframe requests; loss on what it receives needs an `ifb` ingress device): by eye the picture keeps moving
  and freezes are rarer and shorter than before; once in a DM call (the P2P socket). Ask him for the viewer's log
  lines with "Sending keyframe request" and a count of NACK datagrams if he can (the counters are in the core).
- No audio is touched: no sample-exact test, no listening test.

**Documents.**

- `docs/FEATURES.md:156` (Loss recovery): add "A packet parity can't rebuild is asked for again (a NACK, through
  the community relay or straight over a call's socket); the streamer keeps the last half second of packets and
  resends each at most twice, within a tenth of the stream's bitrate, and the viewer holds the frames after it
  up to 150 ms meanwhile. A keyframe is asked for only when that fails."
- `ARCHITECTURE.md:531-533`: make "the sender keeps recent frames for NACK retransmission" accurate (packets, 500
  ms, the caps), and `:488` can add that the relay has no rate limit for NACKs.
- `gpui-client/PARITY.md:166` (8.9): the new tests; **Missing** cleared once both parts land; **Owner:** d2.
- `gpui-client/HANDOFF.md` §4 "NACKs (D-14)" (`:1397-1400`): the new measurement; §6 (a) a11: built; §6 (d) d2
  (`:2066-2069`): "with NACKs served" and the streamer-side netem.
- The comment at `video_receiver.rs:34-39` and the module comment of `video_recv.rs:1-15` ("the NACK / PLI
  maintenance").

**Traps.**

- **No wire or server change.** The relay already routes NACKs (`main.cpp:7630-7656`); don't touch it, even for
  its missing rate limit (that is why the sender's budget exists).
- **The relay picks the first session of the target account with a media endpoint** (`main.cpp:6550-6556`): with
  the same account in voice on two devices, a NACK (and a keyframe request, the same code) may reach the device
  that isn't streaming, which then ignores it. That is the relay's and is not changed here.
- **The relay sends a resend to every watcher**, so a resend costs the relay's upstream once per watcher and every
  watcher who didn't lose that packet gets a duplicate. Viewers must drop duplicates cheaply (step 7).
- **Ghost assemblies.** A resent fragment of a frame held in `pending_delivery`, or a delta's while the chain waits
  for a keyframe, must not start an assembly that is then NACKed (it would turn one loss into a whole frame's
  resend). And a frame must never complete twice: the second copy would fail MLS's replay check
  (`open_video_frame_buf`, `frame_crypto.rs:736-780`) and count as a lost frame with a keyframe request.
- **Resend the same bytes in a channel; reseal in a call.** Never re-seal an MLS frame (a new seal of the same
  `(salt, frame_id)` would reuse a nonce under the same key); never resend an outer call datagram (replay window).
- **Retarget**: clear the history, or a pre-move frame sealed for the old group goes to the new channel.
- **Resources**: the history is allocated once a stream; the datagram is built in its slot instead of a stack
  struct (no copy added); `pace_next` sleeps must happen with the history unlocked; the resend path copies to the
  stack and allocates nothing; no new timer or thread (resends run on the existing receive thread; the viewer's
  NACKs ride the existing 25 ms maintenance passes, which already run while a frame is in reassembly,
  `mod.rs:833-840`).
- **Audio**: nothing here touches samples or audio threads (stream audio is on the voice socket). The only
  indirect effect: under loss, resends add up to 10 % to the streamer's upload, which its voice packets share.
  Not an audio-rule matter (no samples change), mentioned so it isn't a surprise.
- `NACK_MAX_ENTRIES` cuts silently in `UdpNackPacket::new` (`video_packet.rs:395`): split before (step 8).
- A held burst flushes several frames at once into the decoder queue; the queue is time-based (100 ms of waiting,
  64 slots, `gpui-client/crates/decibell-video/src/queue.rs:1-45`) and frames pushed together have waited 0 ms,
  so 150 ms of held frames (18 at 120 fps, under `MAX_PENDING_DELIVERY` = 32, `video_receiver.rs:40`) are taken;
  don't raise `NACK_HOLD` far past that.
- Windows: no `cfg(windows)` code is needed, but the core must stay green in `gpui-client/tools/win-check.sh`.

**Open points.**

1. **Change the viewer too.** Recommended: yes (steps 3-8); serving alone would show no effect at 60 / 120 fps.
2. **The numbers**: `NACK_HOLD` 150 ms, `NACK_RETRY` 70 ms, 2 NACKs, history 500 ms (256 to 2048 packets), 2
   resends a packet, 20 ms between them, 24 per NACK, 10 % of the bitrate. Recommended as given; the hold is the
   one he may want to tune after d2 (longer: fewer keyframes over a far server, longer freezes when a repair fails).
3. **Resends inside or outside the chosen total.** Recommended: outside, capped at 10 % (they happen only under
   loss; reserving room for them would cost the picture all the time).
4. **NACK from the receive event instead of the 25 ms pass** (saves up to 25 ms a repair). Recommended: not now;
   the pass is enough with a 150 ms hold, and it adds no wake-ups.

**Size.** Large: a sender-side history in the hot send path, a serving path, the viewer's NACK timing and
delivery hold, many unit tests, a self-test change and a two-machine test.

---

## a12. 4K at 120 fps stays offered, with a note

**Decided.** 4K at 120 fps stays offered; picking it in Go Live shows a short hint that this machine may not keep
up at that size and rate (`gpui-client/HANDOFF.md:1772-1773`: "picking it in Go Live shows a short hint that this
machine may not keep up at that size and rate"). Measured on the owner's RTX 4080: 1080p120, 1440p120 and 4K60
hold; 4K120 doesn't (`gpui-client/HANDOFF.md:1335-1362`; audit D-13, `gpui-client/docs/audit2-d.md:178`).

**Today.**

- **How 4K at 120 fps is picked.** Go Live offers resolutions 720p, 1080p and "Source" only
  (`gpui-client/crates/decibell-voice/src/go_live.rs:1395-1416`; `StreamResolution`,
  `gpui-client/crates/decibell-model/src/live/voice/go_live.rs:15-58`, "Source" asks the core for 0×0: the
  source's own size within the encoder's ceiling) and frame rates 5 / 15 / 30 / 60 / 120 (`go_live.rs:1417-1429`;
  `VALID_FPS`, model `go_live.rs:120`). No preset reaches 120 fps (Smooth 1080p60, Sharp Source 30, Slides
  Source 5, Data saver 720p30: model `go_live.rs:292-333`). So "4K at 120 fps" is **Advanced → Resolution
  "Source" + 120 fps on a screen of 4K or more**. The dialog doesn't know the screen's size: on Linux the
  portal's own dialog picks the source after Go Live (`go_live.rs:1-14`); on Windows the in-app grid's
  `ListedSource` carries no size (`gpui-client/crates/decibell-voice/src/sources/mod.rs:35-44`).
- **The ceiling**: `hardware_ceiling` (`crates/decibell-core/src/media/encoder_backend.rs:338-344`): Linux every
  codec 3840×2160 at 120; Windows HEVC / AV1 3840×2160 at 120, Windows H.264 2560×1440 at 120. The probe's caps
  carry it (`encoder_backend.rs:479`) into the model's `EncoderCap.max_width / max_height / max_fps`
  (`gpui-client/crates/decibell-model/src/live/voice/codecs.rs:86-99`).
- **What greys or hints today.** Only a software-only machine is limited: `Encoders::can_encode`
  (`gpui-client/crates/decibell-voice/src/codecs.rs:85-100`, "Source" judged at 1440p) greys presets (opacity and
  the tooltip "This computer can't encode this quality: its only encoder is software.", `go_live.rs:1117-1143`),
  Advanced's resolution and frame-rate segments (`go_live.rs:1399`, `:1421`), and `fit_to_encoders` moves the
  settings to an encodable preset (`go_live.rs:293-307`). Hints are `hint_text` (12 px, muted, `go_live.rs:1101-1103`)
  under a `field` (`go_live.rs:1051-1068`): the bitrate's (`:1496`), and the codec's, which is a warning (icon and
  warning colour) when a codec is pinned (`:1450-1468`), followed by "Encoder: <label>" from `Encoders::planned`
  (`:1470`; `codecs.rs:105-110`). The frame-rate field has no hint (`go_live.rs:1512`). Nothing marks a hardware
  limit.

**Change.**

1. Under Advanced's "Frame rate (fps)" field, show the hint **"On a 4K screen, this computer may not keep up with
   120 fps: viewers would see fewer frames."**
2. It shows exactly when: Resolution is "Source", the frame rate is 120, and the encoder the stream would start on
   (`Encoders::planned`) is hardware with a ceiling of at least 3840×2160. So:
   - Linux with any hardware encoder: shown for Source + 120.
   - Windows: shown when the planned encoder is HEVC or AV1; **not** for H.264 (its ceiling is 1440p, so the
     stream is scaled to 1440p120, which holds).
   - Not for 720p or 1080p at 120, not for Source at 60 or below, not on a software-only machine (120 fps is
     greyed out there and can't stay chosen).
   - Before the probe answers (`Encoders::loaded` false) or with no planned encoder: not shown.
   - Presets: none of them can produce it, so nothing there.
3. Muted hint style (`hint_text`), not the warning style: it is a may, not a failure. It appears and disappears
   with the settings, in both layouts (the narrow dialog and the wide options panel both draw `advanced_panel`,
   `go_live.rs:372-378`).
4. Nothing changes in the core, the offer, or what is encoded.

**Where and how.**

1. `gpui-client/crates/decibell-voice/src/codecs.rs`, `impl Encoders` (`:29-111`): add
   ```rust
   /// Source at 120 fps on an encoder whose ceiling is 4K: measured not to keep up at 4K120 (a12, D-13).
   pub fn may_not_keep_up(&self, settings: &StreamSettings) -> bool {
       settings.resolution == StreamResolution::Source
           && settings.fps == 120
           && self.planned(settings).is_some_and(|c| c.hardware && c.max_width >= 3840 && c.max_height >= 2160)
   }
   ```
   (`planned` already returns `None` before the probe has caps.)
2. `gpui-client/crates/decibell-voice/src/go_live.rs`, `advanced_panel` (`:1322-1524`): read
   `let fps_note = encoders.read(cx).may_not_keep_up(s).then(|| hint_text(FPS_NOTE, cx));` next to `planned`
   (`:1333-1334`), give it a probe for self-tests (`decibell_shell::probes::text("go-live-fps-note", …)`, as
   `go_live.rs:1628-1629` does for the audio hint), and pass it as the `hint` of the frame-rate field
   (`field("Frame rate (fps)", None, fps_note, fps, cx)` at `:1512`). Put the text in a `const FPS_NOTE: &str`
   beside `BITRATE_MIN` (`:43`).
3. Screens: `gpui-client/crates/decibell-voice/src/screens.rs:106-111` add
   `screen!("go-live-4k120", "Go Live: Advanced, Source at 120 fps: the note", …)`. `Scene::GoLive` takes a preset id
   (`fixture.rs:72`, applied at `:292-301`), so add a pseudo-id (e.g. `"source-120"`) that sets
   `resolution = Source, fps = 120` there; the fixture's caps are hardware 4K (`fixture.rs:266-282`).

**Tests.**

- Existing: `software_ceilings_grey_presets_out`, `the_planned_encoder_follows_the_codec` (`codecs.rs:153-186`),
  `a_software_only_machine_gets_the_encodable_preset_with_the_most_pixels` (`go_live.rs:1683-1702`), self-test
  `voice-golive-dialog` (`gpui-client/crates/decibell-voice/src/selftests.rs:65`): unchanged.
- New unit test in `codecs.rs`: `the_4k_120_note_follows_the_planned_encoder`: Linux-like caps (H.264 hardware
  3840×2160@120) → true for Source/120, false for Source/60, 1080p/120, 720p/120; Windows-like caps (H.264
  2560×1440 first, HEVC 3840) → false with Auto, true with HEVC pinned; software-only → false; not loaded → false.
- Extend `voice-golive-dialog`: open Advanced, pick Source and 120: the `go-live-fps-note` probe has the text;
  pick 60: it is gone.
- The new screen `go-live-4k120` in each of the four themes, by eye.
- No audio.

**Documents.**

- `docs/FEATURES.md:148` (Go Live): "Picking Source at 120 fps on an encoder that goes to 4K shows a note that the
  machine may not keep up (*native only*)."
- `gpui-client/PARITY.md:159` (8.2): drop a12 from **Missing**; add the unit test, the self-test step and the screen.
- `gpui-client/HANDOFF.md` §6 (a) a12: built; §6 (c) c3 (`:2003-2007`): "pick Source and 120: the note shows".

**Traps.**

- Don't grey or remove 4K120: the owner kept it on purpose.
- Don't judge "4K" by `can_encode`'s 1440p stand-in for Source (`codecs.rs:89-91`): that is for the software
  ceilings; here the planned encoder's ceiling decides.
- Windows H.264's ceiling makes the note wrong there; the `max_width >= 3840` test is what keeps it off.
- The text says "this computer" though only an RTX 4080 was measured; that is the owner's wording ("this machine
  may not keep up").
- No frames at rest: the note is part of the dialog's normal render.

**Open points.**

1. **Wording.** Recommended as in Change 1. Shorter: "At 4K, this computer may not keep up with 120 fps."
2. **Both systems or Linux only.** Recommended: both, whenever the planned encoder can reach 4K. Only Linux was
   measured (its capture copies CPU frames, which Windows' D3D11 path doesn't), but the encoders are the same
   silicon and Windows is unmeasured; the owner can narrow it after e1.
3. **Also under the presets when Advanced is closed** (a saved Source + 120 opens with Advanced collapsed; the
   "Custom: Source · 120 fps · …" note shows, `go_live.rs:1182-1193`). Recommended: Advanced only, as the decision
   says "picking"; if he wants it seen always, add the same text to the Custom note while Advanced is closed.
4. **Muted or warning style.** Recommended: muted.

**Size.** Small: one predicate, one hint, one screen, a few tests.

---

## a24 (9). The update check repeats every 6 hours

**Decided.** While the client runs it checks for an update again every 6 hours: one request each time, nothing
in between (`gpui-client/HANDOFF.md:1806-1807`). Related answers: updates and downloads move to his own site
later ("I want to do the update system and publishing of the client on a website and server I own later",
`HANDOFF.md:1840-1842`), so the feed's address stays in one place; until then only release candidates (GitHub
pre-releases `native-<VER>-rc<N>`, never latest; no `native-v*` release, `HANDOFF.md:1824-1827`).

**Today.**

- `RECHECK_EVERY: Option<Duration> = None` (`gpui-client/crates/decibell-release/src/update.rs:38-40`);
  `FIRST_CHECK_DELAY` 5 s (`update.rs:37`).
- The app's side (`gpui-client/crates/decibell-app/src/updater.rs`): `install` (`:76-109`) arms a one-shot timer
  `first_check_delay()` after the window's first frame (`:99-108`, `:123-130`; `DECIBELL_TEST_UPDATE_DELAY_MS` in
  `dev` builds); `arm` (`:153-160`) spawns `background_executor().timer(after)` and **detaches** it; `check`
  (`:162-190`) starts `Updater::check` unless one runs (`update.rs:177-196`, the `busy` flag), forwards each state to
  `UpdateStore`, and after the check ends re-arms only if `RECHECK_EVERY` is `Some` (`updater.rs:185-187`). "Check
  now" / "Try again" (About, `gpui-client/crates/decibell-settings/src/tabs/about.rs:146-175`; dev pipe
  `update-check`, `gpui-client/crates/decibell-app/src/dev.rs:192-196`) call the same `check`. A disabled
  (development) build never arms (`updater.rs:104`).
- **A latent bug once `RECHECK_EVERY` is `Some`**: every check re-arms a new detached timer, so each "Check now"
  adds a timer chain beside the existing one; timers multiply.
- **The check itself**: `run` (`update.rs:213-244`) fetches the feed (and its `.sig` when a key is baked), and
  downloads only when the feed is newer. A 404 is "no native release yet" → `NotAvailable` (`update.rs:217-221`). A
  cut download is retried up to 3 times within the check, then resumes at the next check (`update.rs:300-316`).
- **Where the states show**: About's status row (`about.rs:136-184`) and, for a downloaded update in self-update
  mode only, the user panel's chip (`gpui-client/crates/decibell-shell/src/user_panel.rs:316-320`).
- **Timers and sleep.** GPUI's `timer` (`gpui-client/vendor/gpui-src/crates/gpui/src/executor.rs:200-205`) is the
  platform's `dispatch_after`: on Linux a calloop `Timer::from_duration` on GPUI's timer thread
  (`gpui-client/vendor/gpui-src/crates/gpui_linux/src/linux/dispatcher.rs:55-88`, `:136-143`), which runs on
  `Instant` (the monotonic clock, which doesn't advance while the machine is suspended); on Windows a relative
  thread-pool timer (`gpui-client/vendor/gpui-src/crates/gpui_windows/src/dispatcher.rs:73-89`; whether it counts
  time asleep was not checked). Dropping a GPUI `Task` cancels it (`gpui-client/vendor/gpui-src/crates/scheduler/src/executor.rs:437`).
  GPUI reports wake-ups: `App::on_system_wake` (`gpui-client/vendor/gpui-src/crates/gpui/src/app.rs:1937-1945`; logind's
  `PrepareForSleep` on Linux, `gpui_linux/src/linux/platform.rs:280`; `PBT_APMRESUMEAUTOMATIC` on Windows,
  `gpui_windows/src/platform.rs:1439-1440`), already used for auto-away (`gpui-client/crates/decibell-platform/src/session.rs:26-32`).
- **The feed's address** is built in one function, `Settings::for_profile` (`update.rs:113-139`), from the build's
  `DECIBELL_UPDATE_REPO` and `DECIBELL_UPDATE_CHANNEL` (`gpui-client/crates/decibell-release/build.rs:48-59`; default
  `sunkhan/decibell`, `native-latest`), the origin `https://github.com` (`update.rs:118`) and `FEED_FILE`
  (`feed.rs:33`). GitHub is also assumed in `HOSTS` (`update.rs:35`), the release-page fallback (`update.rs:153`),
  the download URL check (`feed.rs:120-128`) and the release page check (`feed.rs:133-145`).
- **Release candidates**: the channel `native-latest` is written only by the release workflow on a `native-v*` tag
  (`.github/workflows/gpui-release.yml:9-10`, `:435-444`); candidates are made by hand from a dry run and write no
  feed (`gpui-client/PACKAGING.md:199-218`, which also says a candidate's check is a 404 shown as up to date). So
  until his site exists every check, at start or every 6 hours, answers 404 → "You're up to date."

**Change.**

1. `RECHECK_EVERY = Some(6 h)`. After every check ends — the first one, a timed one, "Check now" or "Try again",
   whatever it found or however it failed — the next automatic check is 6 hours later. There is **one** timer: a
   new arming replaces (cancels) the pending one, so "Check now" moves the next automatic check to 6 h after it.
2. Each automatic check is one check: the feed (and its signature when a key is baked), and the download only when
   the feed is newer. Nothing runs between checks: no retry, no backoff ladder, no polling. A failed check shows the
   same error as today ("Couldn't check: …" with "Try again") and the next attempt is the next 6-hourly one. A cut
   download resumes at that next check (as today).
3. A found update shows exactly as at start: the same states into the same `UpdateStore` (About; the chip once
   downloaded in self-update mode).
4. **Suspend / resume**: the app keeps the wall-clock time the last check ended. On wake: if a check runs, nothing;
   if 6 hours of wall-clock time have passed since the last check ended (or none has run), arm a check
   `WAKE_CHECK_DELAY` = 30 s from now (the network comes back first); otherwise re-arm for what is left of the 6
   hours. One check at most, never a burst. A wall clock that went backwards counts as "just checked" (re-arm the
   full 6 hours).
5. **While an update is already downloaded and waiting for Restart** (self-update, status `Downloaded`): the timed
   check sends nothing and only re-arms (Open point 1). "Check now" still checks.
6. **A timed check's error after an earlier result**: if a timed check fails while the store shows `Available`
   (notify-only) or `Downloaded`, the store keeps that result and the error is only logged (Open point 2). A user's
   check reports errors as today.
7. A development build (mode `Disabled`) never arms, as today. The feed's address is not touched or duplicated.

**Where and how.**

1. `gpui-client/crates/decibell-release/src/update.rs`:
   - `pub const RECHECK_EVERY: Option<Duration> = Some(Duration::from_secs(6 * 60 * 60));` and rewrite its comment
     (`:38-39`) to the owner's decision (2026-12-05).
   - `pub const WAKE_CHECK_DELAY: Duration = Duration::from_secs(30);`
   - A pure function, unit-tested:
     ```rust
     /// How long until the next automatic check: `since` the last check ended by the wall clock
     /// (None: none has ended; Err from SystemTime: the clock went back, treated as zero).
     pub fn next_check_in(since: Option<Duration>, every: Duration, at_least: Duration) -> Duration {
         match since {
             None => at_least,
             Some(s) if s >= every => at_least,
             Some(s) => (every - s).max(at_least),
         }
     }
     ```
2. `gpui-client/crates/decibell-app/src/updater.rs`:
   - `Installed` (`:44-49`) gains `timer: Option<gpui::Task<()>>`, `last_check_end: Option<std::time::SystemTime>`
     and `_wake: gpui::Subscription`.
   - `arm(after, cx)` (`:153-160`): build the same spawned task but store it,
     `cx.global_mut::<Installed>().timer = Some(task)` (the old one is dropped, i.e. cancelled), instead of
     `.detach()`.
   - The timer's task calls a `timed_check(cx)`: if the store's status is `Downloaded` in self-update mode, re-arm
     `RECHECK_EVERY` and return; else `check_from(Origin::Timer, cx)`. "Check now" keeps calling `check` (=
     `check_from(Origin::User, cx)`), so `Hooks::check` (`:217-219`) and `dev.rs`'s `update-check` are unchanged.
   - In `check`'s reader task (`:173-189`): remember the status before; for `Origin::Timer`, if the final status is
     `Error` and the previous was `Available` or `Downloaded`, put the previous back (log the error). When the loop
     ends, set `last_check_end = Some(SystemTime::now())` and `arm(RECHECK_EVERY)` (the existing `:185-187`).
   - `install` (`:76-109`): `let wake = cx.on_system_wake(|cx| on_wake(cx));`, store it in `Installed`. `on_wake`:
     return if the mode is `Disabled` or `updater.busy()`; else
     `arm(update::next_check_in(last_check_end.map(|t| SystemTime::now().duration_since(t).unwrap_or_default()), every, WAKE_CHECK_DELAY), cx)`.
     (Before the first check has run: `since` is `None`, so 30 s.)
   - The first check keeps its own delay (`:104-106`), through the same stored timer.
   - `dev` feature: `DECIBELL_TEST_UPDATE_RECHECK_MS` and `DECIBELL_TEST_UPDATE_WAKE_MS` read like
     `first_check_delay` (`:123-130`), so the release tests don't wait 6 hours; and a dev pipe command
     `update-wake` in `dev.rs` (beside `:192-196`) calling `updater::on_wake`.
   - Rewrite the module doc's "When" and last paragraph (`:5-8`, `:19-20`): one timer, 6 hours, wake handling.

**Tests.**

- Existing: `decibell-release`'s unit tests (`update.rs:411-742`, e.g. `one_check_at_a_time_and_none_when_disabled`,
  `a_download_cut_on_every_attempt_resumes_at_the_next_check`) and `gpui-client/packaging/tests/release_e2e.py`'s
  updater cases (`:200-355`; case 1 checks exactly 2 feed fetches with one "Check now", `:219-232`, which must stay
  true with a 6-hour interval).
- New unit tests in `update.rs`: `next_check_in_counts_from_the_last_check` (None → 30 s; 1 h → 5 h; 6 h and 9 h →
  30 s; 5 h 59 min 50 s → 30 s), and that `RECHECK_EVERY == Some(6 h)`.
- New `release_e2e.py` cases (they run a `dev` build against a fake GitHub, `run_app` `:144-187`), with
  `DECIBELL_TEST_UPDATE_RECHECK_MS=1500`:
  - "re-checks on its interval and only then": over ~4 s, the feed is fetched at start and every 1.5 s, never two
    fetches less than 1.4 s apart;
  - "Check now moves the next check": a `update-check` through the pipe at 0.8 s; the next automatic fetch comes
    1.5 s after that check, and no other fetch appears (no second timer);
  - "a failed check waits for the next interval": the fake answers 500 → an `Error` state, and the next request only
    after the interval;
  - "wake checks once when the interval has passed": with `DECIBELL_TEST_UPDATE_WAKE_MS=200`, sleep past the
    interval's end with the timer pushed (or a long interval), send `update-wake`: one fetch ~200 ms later.
- The owner (HANDOFF §6 (c) c15, `HANDOFF.md:2055-2057`): leave a candidate running across a night's sleep and
  see in its log one `[update]` check after waking (until a real release exists that check is a 404, "up to date").
- No audio.

**Documents.**

- `docs/FEATURES.md:173` (Auto-update): add "*Native:* its own updater (`decibell-release`), checking 5 s after
  start, on Check now, and again every 6 hours while it runs (once after a wake when 6 hours have passed)."
- `gpui-client/PARITY.md:183` (9.11): drop the **Missing** a24 (9); add the new release-test cases.
- `gpui-client/PACKAGING.md:328-331` ("When") and §11 item 8 (`:822-823`): decided, 6 hours, one timer, wake.
- `gpui-client/HANDOFF.md` §6 (a) a24 (9) (`:1806-1807`): built.

**Traps.**

- **One timer.** Re-arming must replace the pending timer, never add one; with today's `detach` a re-arm after
  every check makes timers multiply with each "Check now".
- **Not a polling timer**: a single timer that sleeps 6 hours (GPUI's timer thread on Linux, a kernel thread-pool
  timer on Windows) and wakes nothing in between; the check runs on its own short-lived thread (`decibell-update`,
  `update.rs:182`). A check's states repaint the views that show them (a frame or two), as the start check does;
  nothing draws between checks. The owner chose the 6-hour interval, which is what the resource rule's "no polling"
  leaves room for.
- **Sleep**: don't trust the monotonic timer across a suspend (Linux's doesn't count the time asleep); the wake
  handler and the wall-clock stamp make it right. Don't check the instant the machine wakes (the network is not
  back; that would be a failed check and then 6 hours of nothing).
- **The chip**: a timed check while an update is downloaded would hide "Update ready" for the length of the check
  (`user_panel.rs:316-320` shows it only for `Downloaded`) and make the chip's Restart do nothing meanwhile
  (`quit_and_install` needs `Downloaded`, `updater.rs:195-200`); step 5 avoids it.
- **The address**: add none. The re-check calls the same `Updater::check`, which reads `Settings::for_profile`.
  When the owner's site comes, the GitHub assumptions listed in Today (`update.rs:35`, `:118`, `:126`, `:153`;
  `feed.rs:120-145`; `build.rs:48-59`) are the places to change, all in `decibell-release`.
- Never read `releases/latest` (CLAUDE.md); the check already doesn't (`electron_releases_and_the_latest_flag_are_ignored`, `update.rs:548-584`).
- Windows: nothing `cfg(windows)` is added; GPUI's wake already exists there; `win-check.sh` must stay green.
- No audio.

**Open points.**

1. **Skip the timed check while an update is downloaded.** Recommended: skip (no chip flicker; the staged version
   applies at the next start, whose own check 5 s later finds anything newer). Alternative: check anyway, accepting
   the flicker.
2. **A timed check's error after a found update.** Recommended: keep the found update shown and log the error.
   Alternative: show the error as a user's check does.
3. **`WAKE_CHECK_DELAY`.** Recommended 30 s.
4. **Gather the GitHub assumptions into one origin now.** Recommended: not in this change; do it with the site.

**Size.** Small: one constant, one pure function, the app's timer handling and wake hook, release tests.
