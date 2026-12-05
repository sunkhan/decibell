# Review: streams (a11 part 1 `640b489d`, a11 part 2 `a45d453f`)

Reviewed at head `8b96259a`, by reading only (nothing built or run). Paths from the repository root; line
numbers are HEAD's. "pipeline" = `crates/decibell-core/src/media/video_pipeline.rs`, "receiver" =
`crates/decibell-core/src/media/video_receiver.rs`.

Neither commit touches `proto/` or `src/` (`git show --stat <commit> -- proto src` is empty for both). The only
later commit in `media/` (`ea86a7a2`, a9) does not touch these files' NACK or bitrate code.

---

## a11 (part 1): parity inside the chosen bitrate

### (a) Verdict

**Built as decided**, with two gaps in evidence: the seam test cannot detect the change being removed from the
two starts, and the measurement the note asked to record (wire rate at 10000 / 20000 kbps) is not in HANDOFF §4.

### (b) Rules

| # | Rule | Status | Where |
|---|---|---|---|
| 1 | encoder target = max(1, floor(total × 5/6)) through `FEC_GROUP_SIZE`, every backend | met | `picture_bitrate_kbps` pipeline:810-813; Linux `media/mod.rs:1436-1445` (`bitrate_kbps: picture_kbps`); Windows `mod.rs:1164` → `start_windows_on` → `EncoderThreadConfig` `mod.rs:1303`; the Windows in-thread software fallthrough reads `cfg.bitrate_kbps` |
| 2 | floor, never above the total, never 0 | met | same function; test covers 1..=200000 |
| 3 | headers outside the budget | met (nothing changed) | |
| 4 | flat 5/6 | met | see open point 1 for what that means at the bottom of the slider |
| 5 | UI and `StartStreamReq` keep the chosen total; logs say both | met | `api/streaming.rs:103`, `:732` unchanged; logs `mod.rs:1165`, `:1437`; "picture {} kbps" in both encoder threads |
| 6 | nothing mid-stream | met (the Windows ceiling is `cfg.bitrate_kbps` = picture) | |
| 7 | resends on top, capped | met (part 2) | |

Converted at exactly one level (the two `start_*`), not also in `api/streaming.rs`: the "don't convert twice" trap
is respected. `set_total_bitrate` (part 2) gets the chosen total (`api/streaming.rs:217`), correctly not the
picture's.

### (c) Open points

1. Flat 5/6: taken (recommended). Consequence, by arithmetic from `send_wire` (a parity datagram is always 1243
   bytes, a 1-chunk frame has none): 10000 kbps at 60 fps → about 10.1 Mbps of payload + parity; 3000 at 60 →
   about 3.2 Mbps; **3000 at 120 → about 3.8 Mbps (+27 %)**; **1000 at 60 → about 1.45 Mbps (+45 %)**. The note
   knew this (rule 4). FEATURES 8.1 says flatly "The video bitrate is all the stream sends", which is not true at
   those corners; nothing measured says how far off the presets are.
2. Headers outside: taken.
3. Hint wording: the proposed sentence, `gpui-client/crates/decibell-voice/src/go_live.rs:1502`.

### (d) Findings

**should fix**

- P1-1. `media/mod.rs:1871-1888` `native_start_config_uses_picture_bitrate` asserts
  `encoder_config_kbps(t) == picture_bitrate_kbps(t)`, which is the body of `encoder_config_kbps`
  (`mod.rs:1047-1049`). It passes if `start_linux` / `start_windows` go back to passing `total_kbps` to the
  encoder config. The note allowed a seam test, but this one tests nothing of the starts; PARITY 8.9 lists it as
  evidence for "parity inside the chosen bitrate". No test fails if the change is removed from either start.
- P1-2. The measurement is missing. The note's Tests: run `DECIBELL_GOLIVE_MEASURE=10000` and `=20000` and record
  in HANDOFF §4 that the payload sent is about the chosen number. The counters and the print exist
  (`stream_counters.rs`, `golive_hw.rs:96-123`), HANDOFF §4 got only the sentence that the old tables were taken
  before a11. So "the total sent is the chosen number" rests on arithmetic alone.

**minor**

- P1-3. `docs/FEATURES.md` Go Live row: "The video bitrate is all the stream sends" without "about" and without
  the low-bitrate / high-frame-rate exception (open point 1 above).

### (e) Tests

| Named by the note | Present | Asserts | Gap |
|---|---|---|---|
| `the_picture_gets_five_sixths_of_the_chosen_total` | pipeline:1368-1389 | the table of 7 values, `f(1) == 1`, 1 ≤ f(t) ≤ t for 1..=200000 | none |
| start config carries the picture bitrate (or a seam) | `mod.rs:1879` | a tautology | P1-1 |
| measurement mode prints picture / parity | `golive_hw.rs:96-123` | prints only | numbers not recorded (P1-2) |

Existing tests: none edited by `640b489d` (the test hunks are additions only). `stream_counters::sent` changed
signature; its one caller was updated.

### (f) Documents

FEATURES 8.1 and 8.9, PARITY 8.9, HANDOFF §6 (a) a11: updated and match the code, except P1-2 / P1-3.

### (g) Scope

Nothing outside the change.

### (h) Unconfirmed

- Windows still compiles (`start_windows_on`'s parameter renamed, the log line): read only; the Windows Native
  Check confirms.
- The hint's longer sentence fits the Advanced panel at the 800 px minimum: needs a capture.

---

## a11 (part 2): senders serve NACKs

### (a) Verdict

**Built with differences**, no blocker found. The sender half matches the note rule for rule. The viewer half
matches the note, and inherits two gaps from the note's own design (S2-1: at 120 fps about a quarter of the holes in
a frame's last parity group still end in a keyframe request with no NACK sent; M2-1: a wholly lost frame beside a
NACKed one waits 150 ms for nothing). One real race on the sender (S2-2, low consequence). The measurements the note
asked for are not recorded.

### (b) Rules

| # | Rule | Status | Where |
|---|---|---|---|
| 1 | history of video datagrams only, fixed slots, frame ring of 64; capacity clamp(total×1000/8/2/1200, 256, 2048); allocated once on the first frame; built in the slot (no extra copy); cleared on retarget | met, one race | `SendHistory` pipeline:175-260; `history_capacity` :83-89; `ensure` :200-205 called at :701; in-slot write :727-749; `retarget` :519-523. Race: S2-2 |
| 2 | serve: frame known and ≤ 500 ms, slot still holds (frame, index); ≤ 2 resends, ≥ 20 ms apart; ≤ 24 per NACK; 10 % token bucket holding 1 s; byte for byte; no pacing, current route; counted | met | `lookup` :230-248; `resend` :529-577; `ResendBucket` :131-173; counters `stream_counters.rs` `nack_served` |
| 3 | NACK a hole once `highest_index` is past its group's end; tail after 40 ms quiet | met | receiver:1064-1071, `group_end_for` :419-423 |
| 4 | only what can be delivered (keyframe, or delta with a live chain not behind the cursor) | met | receiver:1053-1058 |
| 5 | retry after 70 ms, 2 NACKs, then keyframe | met | receiver:1074-1085 (`NACK_RETRY` :44) |
| 6 | hold 150 ms while a predecessor has a live NACK, else 25 ms | met as written; gaps S2-1, S2-3 | `expire_pending` receiver:704-746, `predecessor_has_live_nack` :662-697 |
| 7 | late duplicates start nothing (held frame: fragment and parity) | met | receiver:894-898, :981-985 |
| 8 | split at 64 | met (twice: receiver:1088-1103 and `mod.rs:822`; the second is then a no-op) | |

### (c) Open points

1. Viewer changed too: yes.
2. Numbers: all as recommended (150 / 70 ms, 2 NACKs, 500 ms, 256-2048, 2 resends, 20 ms, 24, 10 %).
3. Resends outside the total, capped at 10 %: yes.
4. NACKs stay on the 25 ms pass: yes (no new timer, no new thread).

### What the brief asked to look at

**Sender, bound and allocation.** At most 2048 × 1245 B ≈ 2.4 MiB + metadata, one allocation on the stream's
first frame (`ensure`, pipeline:200), freed with the sender; time bound 500 ms from the frame's start (`sent_at`
= `started`, :702). Per packet on the send path: one uncontended mutex lock, the datagram written straight into
its slot (it replaces the old stack struct, so no copy added), no allocation. The existing
`a_steady_sealed_stream_allocates_nothing_to_seal` (`video_send_tests.rs:105-145`) counts allocations from
frame 30 on with the history in place, so it covers this. Per NACK: a 1245-byte stack buffer, no allocation
(`load_full` is a refcount bump); `Control::Nack` is a 136-byte `Copy` value.

**Locking.** The send thread holds the history lock across `socket.send` for each datagram (pipeline:727-749,
as the note wrote it); pacing sleeps are outside the lock (:724). `resend` holds it per index for the lookup and
the copy and sends outside (:544-572). So a NACK waits at most one `sendto`; the send thread waits at most one
1245-byte copy. `serve_nack` also takes the global frame-sink mutex once per NACK (:940-946), written only at
start / stop.

**Hostile or broken viewer.** A flood: bounded by the bucket (10 % of the total, 1 s burst), 2 resends a
datagram, 24 a NACK; cost per refused index is one lock and a scan of 64 frame records. Sequence numbers never
sent, an index ≥ the frame's chunks, an overwritten slot, a frame older than 500 ms: `lookup` returns `None`
before the bucket is touched. A count that lies: clamped by `NackFragment::parse` (`video_packet.rs:205-217`)
to 64 and to the bytes present; a 71-byte NACK yields `Control::None`. The same index repeated in one NACK: sent
once (20 ms rule; tested). After the stream stopped: `active_sender()` is `None`. A NACK for another stream: the
relay addresses by `target_id`; the client does not check it and need not (one sender per process). Frame ids
are sequential from 0, so a member who is not even watching can make a streamer spend the full 10 % all the time,
and the relay multiplies each resend by the number of watchers: that is the accepted bound of the note, stated in
ARCHITECTURE.

**Sealing.** Channel: the slot holds the `VIDEO_SEALED` datagram as first sent (chunk of the frame sealed once),
resent unchanged; the viewer opens the frame once, after reassembly, so no nonce or replay rule sees a resend
(a frame can't complete twice: receiver:894-898 and the cursor checks). Test
`a_nacked_packet_is_resent_byte_for_byte` (plain and sealed). Call: the stored inner `VIDEO` datagram goes
through `MediaSocket::send`, sealed with a fresh counter; test `a_call_resend_is_sealed_afresh_and_opens`
checks the outer bytes differ and the peer's window accepts it.

**Viewer timing.** Clean session: no added delay; the 150 ms hold needs a frame held behind a predecessor that
has a missing fragment that is NACKed or NACKable. A tail still arriving is not "live" (receiver:428-447), so a
frame merely overtaken by its successor keeps the 25 ms rule. When the resend never comes: NACK 1 at ≤ 25 ms,
NACK 2 70-95 ms later, both spent 70 ms after that → `want_pli` (receiver:1075-1078) and the hold drops to 25 ms
(:686-690), so the keyframe request goes out about 140-190 ms after the hole became certain (before: 25-50 ms).
That extra ~125 ms of freeze is paid whenever nobody serves: a streamer on a build before this one, the relay
picking the account's other device (the note's trap), a refusal for budget. By frame rate:
- 5 fps: the successor is 200 ms away, so the NACK rounds are over before anything is held; a keyframe is asked
  for at about 140-165 ms if unanswered. See M2-3 for spurious tail NACKs at this rate.
- 30 / 60 fps: a hole behind the newest group is NACKed within one pass; a hole in the last group after 40 ms
  quiet; at 60 fps the successor's 25 ms hold ends at ≥ 41.7 ms, just after the 40 ms, so the NACK goes first
  (a margin of 1.7 ms that packet bunching can remove: S2-1).
- 120 fps: S2-1.
Reordering: a pass that falls between a fragment of the next group and a delayed pair (fragment + parity) sends
one needless NACK; harmless. Duplicates (the original after the resend, another viewer's resend, a network
duplicate): overwrite without counting (`insert` returns false), or dropped by the cursor / held-frame checks.
FEC: a single loss per group is never NACKed (tests); parity for a held frame is dropped instead of being kept as
"early" (tested).

**Relay.** `src/community/main.cpp:7630-7656`: a NACK of 71..=199 bytes from an authenticated `sender_id` is
relayed with the sender zeroed to the uid in `target_id` (`relay_nack`, :6545-6558, first session of the account
with a media endpoint), with no rate limit and no check that the requester watches. The client sends the full
199-byte struct (`UdpNackPacket::wire_bytes`), `sender_id` = its UDP key, `target_id` = the uid the relay stamped
on the stream: all inside what the relay accepts. A resend is an ordinary `VIDEO` / `VIDEO_SEALED` datagram and is
broadcast to every watcher (:7658-7720). No server change is needed; none was made.

**DM calls.** Same engine: the peer's NACK arrives on the call's video receive thread (sealed socket,
authenticated), `serve_nack` finds the one active sender, the resend is sealed afresh. Both peers streaming at
once is fine (each side's frame ids are its own sender's). The viewer rules apply unchanged.

### (d) Findings

**should fix**

- S2-1. **At 120 fps, an unrecoverable hole in a frame's last parity group (or anywhere in a frame of ≤ 5
  chunks) is still given up without a NACK in about a quarter of the cases.** receiver:1064-1071 NACKs such a
  hole only after the frame was quiet for `nack_timeout` (40 ms); `predecessor_has_live_nack` (:695 →
  `assembly_has_nackable_missing` :428-447) counts it as live only from that moment; until then the successor's
  hold is `DELIVERY_HOLD`. At 120 fps the successor is held from about 8.3 ms, so a maintenance pass falling
  between 33.3 and 40 ms after the lossy frame's last fragment (6.7 ms of the 25 ms cadence, about 27 %) runs
  `expire_pending` first (:1042), finds no live NACK, drops the chain and asks for a keyframe. At 60 fps the
  window is closed by 1.7 ms (hold ends at 41.7 ms) and opens whenever the successor arrives less than 15 ms
  after the lossy frame (jitter, bunching). At 120 fps and ≤ ~6.9 Mbps total every delta is ≤ 5 chunks, so
  there every unrecoverable hole is of this kind. No worse than before the change, but the decision's benefit is
  missing there. The note's rules 3 and 6 have the same gap. Fix either way: treat a predecessor with a missing
  fragment and not yet quiet for 40 ms as live, or NACK a frame's tail as soon as any fragment of a later frame
  has arrived (that proves the tail was sent). No test covers a tail hole with a held successor.
- S2-2. **A frame sealed for the old channel can enter the history after `retarget` cleared it.** `send()`
  takes the route at pipeline:612 and seals the frame (:620-629) before `send_wire` calls `begin_frame`
  (:699-703), which is where the history epoch is read. A `retarget` (:519-523, from `move_stream_to_channel` on
  another thread) that runs in between bumps the epoch first, so the frame gets the *new* epoch and its
  datagrams, sealed under the old group's keys and sent on the old socket, are stored. A NACK naming that frame
  id (ids are sequential, so guessable) is then served on the new socket: the trap "a datagram sealed under the
  old group's keys must never go out on the new socket". The window is one frame's sealing time per move;
  what leaks is ciphertext the new channel's members can't open unless they were in the old group. Fix: read the
  epoch (or keep the route `Arc` and compare it) where the route is loaded. `retarget_forgets_what_was_sent_before`
  tests only the sequential case.
- S2-3. **The measurements the note asked for are not recorded.** HANDOFF §4 "NACKs (D-14)" now describes the
  design and gives no number from `voice-watch-lossy` with NACKs served (NACK datagrams sent, fragments filled,
  keyframe requests over 20 s beside the earlier 18). PARITY 8.9 replaced the measured "54-56 of 60 pictures a
  second" with the assertion's bound "> 30 pictures a second". Whether the change reduces keyframe requests on
  the local stack is therefore not on record.

**minor**

- M2-1. A wholly lost frame next to a NACKed one holds the chain 150 ms for nothing. Cursor at 10; frame 10
  lost entirely (nothing to NACK), frame 11 in reassembly with a NACKable hole, frame 12 held:
  `predecessor_has_live_nack` (receiver:673-696) is true because of 11, so 12 waits up to 150 ms and 11's
  packets are resent, although 10 can never arrive. Burst loss produces exactly this. The keyframe request comes
  ~125 ms later than it could. (The note's rule 6 reads the same way.)
- M2-2. The viewer puts up to 64 indices in a NACK and counts one of its two tries for each (receiver:1082-1084);
  the sender serves 24 per NACK and silently skips the rest (pipeline:541-543). A frame with 25-48 holes needs
  both rounds (+70 ms); with more than 48 in one NACK datagram's worth it can't be repaired and ends in a
  keyframe request after the full wait. The note said "the rest the viewer asks for again": it does so once.
- M2-3. 5 fps, frames of 25-48 datagrams (about 24-58 KB): `pace_plan` sends them in two bursts 50 ms apart
  (budget 100 ms / 2). A viewer's pass between 40 and 50 ms sees the frame "quiet for 40 ms" and NACKs the whole
  second burst before it was sent (receiver:1064-1065). The sender refuses them (slots not written yet), nothing
  is resent, but each index has used one of its two NACKs and a NACK datagram went through the relay. The 40 ms
  rule is the old one; it now has a cost.
- M2-4. `RESEND_DEDUPE` (20 ms, pipeline:79) is shorter than the spread of several viewers' NACKs for the same
  upstream loss (their passes are up to 25 ms apart, plus path differences): two viewers 20-25 ms apart take both
  resends of a datagram in the first round, twice the budget, and leave none for the 70 ms retry.
- M2-5. PARITY 8.9's Windows / owner cell still reads "owner: no step yet" while the status is "needs owner"
  and the evidence names HANDOFF §6 d2; d2 itself was updated. Consistent enough, but the row has no item for
  listening / watching the 150 ms hold specifically (the one number the note says he may want to tune).
- M2-6. `the_history_is_bounded_by_the_bitrate` checks the capacity function and the first allocation; nothing
  checks that a frame with more chunks than the ring (it wraps onto itself, pipeline:210, :226) is served
  correctly for the indices that survive. By reading it is (the per-slot `(frame_id, index)` check, :244).

### (e) Tests

All 17 tests the note names exist, under the note's names:

| Test | Where | Asserts | Could pass with the change removed? |
|---|---|---|---|
| `written_video_datagrams_match_the_struct` | `video_packet.rs:661` | in-slot writer == struct bytes over 5 cases incl. empty, oversized chunk, 32-byte and over-long sender | no |
| `nack_fragment_reads_what_viewers_send_and_the_relay_relays` | `video_packet.rs:716` | 199 B, zeroed sender, 71 B → no indices, < 71 → None, lying counts clamped | no |
| `a_nacked_packet_is_resent_byte_for_byte` | `video_send_tests.rs:346` | plain and MLS-sealed: resent bytes == originals; counters move | no |
| `a_call_resend_is_sealed_afresh_and_opens` | `:389` | outer differs, counter differs, peer opens, inner equal | no |
| `a_packet_is_resent_at_most_twice_and_not_twice_in_20_ms` | `:442` | exact (resent, refused) at 0 / 19 / 20 / 100 ms on the virtual clock; repeated index; 24 cap | no |
| `resends_stay_inside_a_tenth_of_the_bitrate` | `:483` | bytes on the wire ≤ 125000 at once, within one datagram of it; +25 % after 250 ms | no |
| `nothing_older_than_half_a_second_is_resent` | `:551` | served at 499 ms, refused at 501 ms, one datagram on the wire | no |
| `retarget_forgets_what_was_sent_before` | `:577` | nothing on either socket for a pre-move frame; post-move frame on the new socket only | no (sequential only: S2-2) |
| `the_history_is_bounded_by_the_bitrate` | `:608` | 512 / 256 / 520 / 1562 / 2048; lazily allocated | no |
| allocation-free warm send path | existing `a_steady_sealed_stream_allocates_nothing_to_seal` `:105` | 0 allocations over 60 frames with the history present | covers it without being edited |
| `a_hole_parity_cannot_fill_is_nacked_at_the_next_pass` | receiver:1966 | no NACK inside the group, `[1, 2]` right after fragment 5, no sleep | no |
| `a_single_loss_per_group_is_never_nacked` | receiver:1990 | real XOR parity, 0 NACK / 0 PLI at every step | (would pass before too: a guard) |
| `a_frame_waits_up_to_150_ms_for_its_nacked_predecessor` | receiver:2031 | held at 60 and 140 ms, NACK 2, in-order delivery without discontinuity; given up past 150 ms; whole frame lost → 25 ms | no |
| `an_unanswered_nack_ends_in_one_keyframe_request` | receiver:2106 | NACK, nothing at 35 ms, NACK 2 at 75, nothing, one PLI, none on the next pass | no |
| `a_resend_for_a_held_or_delivered_frame_starts_nothing` | receiver:2164 | no assembly, no early parity, no NACK / PLI | no |
| `deltas_are_not_nacked_while_waiting_for_a_keyframe` | receiver:2203 | cold, after `frame_lost`; a keyframe is NACKed | no |
| `more_than_64_missing_are_split` | receiver:2238 | 94 → 64 + 30, round trip through the wire | no |
| `a_lost_pair_in_a_group_is_repaired_by_a_resend` | `video_recv_loss_tests.rs:200` | end to end on loopback through `on_datagram` → `serve_nack`, plain and sealed: order, payloads, no discontinuity, 0 PLI, pool balanced | no |

**Existing tests edited** (one): `gap_behind_the_newest_fragment_is_nacked_but_not_the_tail`
(receiver:1398). Was: `nack_timeout` 5 ms, fragments 0, 1, 3, sleep 7 ms, fragment 4, expect NACK `[2]`. Is:
`nack_timeout` 40 ms, fragments 0, 1, 3, 4 → no NACK; fragment 5 → NACK `[2]`, no sleep. Justified by rule 3
(under the new rule index 2 is not NACKable while the newest fragment is still in its group) and stricter than
before (it now also asserts the "not yet"). The commit message says so. The note expected three timing tests to
need changes; `missing_packet_detected`, `tail_of_a_frame_still_arriving_is_not_nacked` and
`a_stalled_frame_nacks_its_tail` are unchanged and, by reading, still hold under the new rules. No assertion was
weakened or deleted. `video_recv.rs`'s control test gained NACK cases.

Self-test `voice-watch-lossy` (`gpui-client/crates/decibell-voice/src/selftests/lossy.rs`): two new `ensure!`
(`nacks_sent > 0`, `nack_filled > 0`), every earlier check kept, no bound on keyframe requests (as the note
said). Not run by me.

Gaps: S2-1's case (tail hole + held successor at 120 fps timing); S2-2's interleaving; M2-6.

### (f) Documents

- `docs/FEATURES.md` 8.9: the note's sentence, matches the code.
- `ARCHITECTURE.md` §6.1 / §6.3: relay has no NACK limit; the history and its caps; matches.
- `gpui-client/PARITY.md` 8.9: `needs owner`, **Missing** cleared, all test names present and real; "> 30
  pictures a second" replaces a measured figure (S2-3).
- `gpui-client/HANDOFF.md` §6 (a) a11: both parts marked built; d2 reworded with NACKs served, streamer-side
  netem and "once in a DM call"; §4: no new numbers (S2-3).
- Comments: `DELIVERY_HOLD` / `NACK_HOLD` (receiver:34-44) updated. The stale comment at `mod.rs:759-761` ("with
  a 50ms NACK timeout … reacts within ~75ms") was not.

### (g) Scope

- `UdpKeyframeRequest::to_bytes` was also given a `wire_bytes` twin (`video_packet.rs:387-397`); the keyframe
  request send still uses `to_bytes` (`mod.rs:834`). Harmless, not asked for.
- `fill_id` made `pub(crate)`. Needed.
- Nothing else outside the change; no audio code touched.

### (h) Unconfirmed

- Whether the unit tests pass, and `voice-watch-lossy` with its two new checks: not run here.
- S2-1's 27 % is from the code's timings (uniform pass phase); the number of keyframe requests at 120 fps under
  2 % loss before / after would confirm it (`DECIBELL_MEDIA_IMPAIR` self-test at 120 fps, or d2).
- S2-2 needs a test that retargets between the route load and `begin_frame` (a hook in the sealing step) to
  show a served pre-move frame.
- Concurrent `MediaSocket::send` on a sealed socket from the send thread and the receive thread (resends) was
  already the case for PINGs and keyframe requests; I did not re-audit the sealed counter for it.
