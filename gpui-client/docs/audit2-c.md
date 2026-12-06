# Audit 2, part C: §7 Voice channels (2026-12-03)

Auditor C. Scope: `docs/FEATURES.md` §7 (rows 7.1 to 7.17) in the native client (`gpui-client/`) and the shared
core's audio and MLS code (`crates/decibell-core/src/media/`, `crates/decibell-core/src/e2ee/`). Read only: nothing
fixed, nothing built (so no unit test was run here: unit tests named below were read, not run). Self-tests ran on
the frozen build `.worktrees/land/gpui-client/target-nolto/release/decibell` (head `52052311`; the branch head
`7c2ed173` differs from it only in `HANDOFF.md`) through `tools/selftest.sh`, against the local stack, with the
owner at the desktop.

Paths: `K/` = `crates/decibell-core/src/`, `G/` = `gpui-client/crates/`, `C/` = `src/community/`.

## Summary

**41 findings** (and C-42 to C-46, added by the fix agents on 2026-12-04). By kind: 11 bug, 16 untested, 6 question, 4 missing, 4 differs. By severity: S1 0, S2 4, S3 20,
S4 17. The four S2 are untested audio that every new profile runs or that changes what is heard, under CLAUDE.md's
audio rule (a sample-exact test and the owner's listening test), which none of the owner's new audio features meets.

**PARITY after this audit:** 0 `done`, 4 `needs owner` (7.1, 7.2, 7.7, 7.11), 13 `partial` (7.3 to 7.6, 7.8 to
7.10, 7.12 to 7.17). 7.6, 7.9 and 7.10 were `done` and 7.8 `needs owner`: each has a rule without a self-test that one could make here
(stereo stream audio; no keys → no voice and plaintext dropped; the popover's drawn ping / loss; the no-SPEAK mic),
so by the brief's definition they are `partial`.

**The ten that matter most**
1. C-20 (S2, untested): Studio Mode's path (stereo capture → gate → stereo Opus → `FLAG_STEREO` → stereo decode →
   mix) has no sample-exact test and no self-test; the existing tests compare samples where the code does nothing.
2. C-27 (S2, untested): spatial audio has no sample-exact test, no receive test with it on, no self-test of the popover.
3. C-3 (S2, untested): the system-wide echo reference, its second stage and Enhanced suppression have no test that
   sees them run or measures echo removal; every new profile has echo cancellation on with that reference.
4. C-12 (S2, untested): automatic sensitivity, on by default, never runs in a self-test (the tests switch it off).
5. C-4 (S3, bug): `pactl` and PipeWire thread joins run synchronously on the voice thread at device / AEC / Studio
   changes, where the voice rings hold one device pull plus 10 ms.
6. C-21 (S3, bug): switching Studio Mode while talking leaves the talkspurt open on the wire, reopens the mic, and
   empties each listener's ring for that person without a fade (a click).
7. C-28 (S3, bug): switching Spatial Audio in a session empties every peer's ring without a fade (a click in everyone
   talking).
8. C-15 (S3, bug): voice self-tests (AEC left at its new default, devices pinned to the test sink) start the cascaded
   loopback on the desktop's real default sink: observed 352 times on the owner's headset monitor during this run.
9. C-24 (S3, question): in a channel, sealed Opus frames of 1,172–1,199 bytes are dropped without a log; Studio Mode
   at 320 kbps is where frames get that large (not measured).
10. C-25 (S3, bug): in Studio Mode the dimmed auto-sensitivity switch reads off but a click flips the hidden setting,
    with nothing visible changing.

Also worth the owner's eye: C-1 (streams filling the grid hide every person, us included, with no "+N more"),
C-40 (what listeners hear at the now-periodic MLS epoch changes), C-5 / C-6 (the Linux loopback's `ready` flag, the
second stage not following a new OS default), C-9 (whether the whole-system reference dulls a headphone user's own
speech).

**Self-tests run** (frozen build `52052311`, `tools/selftest.sh`, logs kept under
`~/.cache/decibell-dev/scratch/audit2-c/logs{1,2,3}/`). 31 distinct tests; **every one passed** when the desktop
was unlocked. 16 of them first failed while the owner's session was locked (`loginctl` `LockedHint=yes` seen from
15:41 to 16:02; the failures are "timed out … waiting for server-tile:1 on screen", "… for Settings → Audio" and
`voice-watch`'s "received 24.8 frames/s of a 60 fps stream", logged with "platform session locked"); all 16 were run
again at 16:03 with the session unlocked and passed (`voice-watch`: 60.0 received / decoded / presented per s).

| self-test | rows | result |
|---|---|---|
| voice-join | 7.1, 7.3, 7.9, 7.10 | PASS |
| voice-switch, voice-cues, call-ring, call-voice-exclusive | 7.1 | PASS |
| settings-log-out-voice | 7.1 | FAIL (locked), PASS on rerun |
| voice-member-drag, voice-member-drag-refused | 7.2, 7.8 | PASS |
| voice-two-streams, voice-focus-view | 7.3, 7.8 | PASS |
| voice-speaking-idle | 7.3 | PASS (first try) |
| voice-watch, people-voice-nickname | 7.3 | FAIL (locked), PASS on rerun |
| voice-processing, voice-bitrate | 7.4 | FAIL (locked), PASS on rerun |
| voice-audio-tab, settings-audio-meter | 7.5, 7.6 | FAIL (locked), PASS on rerun |
| hotkeys-focused, hotkey-cli, join-type-to-focus-hotkeys | 7.5, 7.11 | PASS |
| voice-devices | 7.6 | FAIL (locked), PASS on rerun |
| voice-user-gain, user-menu-moderation | 7.7 | FAIL (locked), PASS on rerun |
| voice-mute, voice-stream-audio | 7.8 | FAIL (locked), PASS on rerun |
| settings-audio-in-voice, settings-audio-in-call | 7.15 (the meter only) | FAIL (locked), PASS on rerun |
| hotkeys-layout, settings-keybinds-record | 7.11 | PASS |
| voice-hotkey-actions, settings-keybind-mouse-guide | 7.11 | FAIL (locked), PASS on rerun |

No self-test exists for 7.12 to 7.17's own rules (C-26, C-27, C-34, C-36, C-38, C-39).

**Not checked, and why:** anything by ear (the owner's listening tests: Studio, spatial, Enhanced, echo with the
system reference, the chirps); unit tests (building is not allowed here, so none was run: each named below was read);
Windows code paths (C-8 read only); what PipeWire reports when a loopback's sink goes away (C-5); how long `pactl` and
the loopback joins stall the voice thread (C-4); Opus frame sizes in Studio Mode (C-24); two-machine behaviour (the
privacy code read on two machines, C-39 / C-40).

## 7.1 Join / leave / switch

Verdict: holds. `voice-join`, `voice-switch`, `voice-cues`, `call-ring` and `call-voice-exclusive` pass (the
switch shows us in Squad 6 ms after the click; Connect / Disconnect sounds recorded); the owner's commits didn't
change the join path except that every join now also replays spatial positions (C-31) and, with Studio Mode on,
opens the mic twice (C-22). Left for the owner: the sounds by ear.

## 7.2 Sidebar rosters

Verdict: holds. `voice-member-drag` (drag onto Squad and back, the pulse, the user menu's moderation) and
`voice-member-drag-refused` pass. Left for the owner: whether the renderer's 3 % swell is wanted (quirk #72).

## 7.3 Voice view

Verdict: the unified grid, the dock (mute, deafen, Spatial Audio, share / stop sharing, stream sound, Stop watching
while a stream is focused, Disconnect) and the full-stage focus match the row; `voice-two-streams` and
`voice-focus-view` pass (results at the top), but nothing reads the grid's order or sizes, and the layout's
capacity rules hide people (and us) without a trace when streams fill the stage.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-1 | question | S3 | When streams fill the grid's capacity no person gets a tile and no "+N more" appears (the overflow tile needs `people_cap > 0`), and the person list is cut to zero even for pinned users, ourselves included; streams past the capacity get no tile at all. At 800 × 600 the capacity is a handful of tiles. Intended? | `G/decibell-voice/src/layout.rs:123-137`, `:186-212` (`truncate(slots)` at `:210`); `G/decibell-voice/src/pane.rs:184`, `:228-253` | S | **Decided a2 and built:** one tile always reserved for people ("+P more" when 1 tile left), "+N streams" tile with popover for overflow streams, watched streams kept first, us kept first when pinned overflow, no swap timer at 0 person slots; 7 unit tests + `voice-grid` case.
| C-2 | untested | S3 | No self-test draws streams and people in one grid and reads their order (streams first) and equal sizes, and none clicks the fullscreen bar's mute, deafen, volume, Stop watching or exit; the layout's unit tests check the numbers, not what is drawn. (`voice-watch`, cited by PARITY for this row, failed once while the desktop was locked and passed on the rerun: 60.0 received / decoded / presented per s.) | `G/decibell-voice/src/selftests.rs:1667-1828`; `G/decibell-voice/src/layout.rs:343-364` | M | **Fixed (the grid half): voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-grid`; the fullscreen bar's half is another agent's)

## 7.4 Audio processing

Verdict: the chain is in the order the row gives (input gain, 80 Hz high-pass, AEC3, optional second AEC3,
RNNoise or DeepFilterNet3, AGC, soft limiter), the defaults of a profile without the fields are on / Standard / on
and a saved value is kept, adaptive FEC follows the loss seen, and the capture path allocates nothing per frame
except inside the `aec3` crate. DeepFilterNet3 runs inline on the voice pipeline thread (no thread of its own) and
allocates nothing per frame (asserted). What is new since `2e4afc77` (the system-wide echo reference and its
second stage, Enhanced, the new defaults) has unit tests only; the loopback has blocking work on the voice thread
and edge cases where the echo reference goes wrong. (The note of the stopped audit, `partial-aec-loopback.md`, was
checked lead by lead: what is confirmed is below; its item 10, the defaults reaching only new profiles, is what the
row itself says, so it isn't a finding.) `voice-processing` (AEC off, NS 1, AGC off at the channel's start, NS 3 on
the change, the same at a call's start, from the engine's log) and `voice-bitrate` pass.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-3 | untested | S2 | No test measures echo removal, the choice between Decibell's own mix and the system loopback, the fallback, or the second stage starting; no self-test reads the "AEC3 switched to system-wide speaker loopback" / "Cascaded secondary AEC3 active" logs or reads the defaults back from a fresh profile. `voice-processing` changes the session to level 3 (which the core maps to DeepFilterNet3) but asserts only the "NS level=3" line, not that Enhanced was built. Fresh profiles start with AEC on and the whole system as reference: the audio rule applies. | `K/media/pipeline.rs:1074`, `:1110`; `G/decibell-voice/src/selftests.rs:1836-1838`, `:1877`; `K/media/capture_chain.rs:1806-1836` (asserts only `!= i16::MIN`) | M **Fixed (unit tests a–d): core: test echo cancellation with the system reference and Enhanced's delay (audit 2, C-3)** (`K/media/aec_tests.rs`, seam `K/media/aec_reference.rs`; measured ERLE 64.9 dB one stage, 53.8 dB cascaded against 5.7 without the second stage, 62.6 dB through the loopback and 0.6 after its failure, own speech −0.52 dB; Enhanced exactly 1,440 samples late. The self-test parts are not done here) | **Self-test: voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`voice-echo-reference`: a new profile reads back echo cancellation on; in Lounge the reference is the system loopback of the voice output (the engine's log, its capture stream on the test sink's monitor); the voice output on a second test sink starts the cascaded stage (log, both loopbacks on the test's sinks): these pass every run; the echo removal it also measures failed in 7 runs of 8: C-46)
| C-4 | bug | S3 | Blocking work on the voice pipeline thread: `pactl get-default-sink` runs synchronously with no timeout (when a voice output is pinned or the stream output is separate), and replacing or dropping a loopback joins its PipeWire thread inline; both happen on an output-device change, the separate-stream switch, a stream-output change, the echo-cancellation toggle and Studio Mode off. That loop refills the voice rings, which hold one device pull plus 10 ms, so a stall longer than that is a gap in every voice. Stall length not measured. | `K/media/aec_loopback.rs:97-127`, `:250-267`; `K/media/pipeline.rs:768`, `:840`, `:877`, `:897`, `:988`; `:215-218` | M **Fixed: voice core: the echo canceller's reference off the voice thread, following the default, never a test's desktop (audit 2, C-15, C-4..C-7)** (measured: the lookup 3.4–5.0 ms here, a join 0.35–0.62 ms; a 300 ms lookup stalled the loop 300.5 ms with 27 short pulls, now 0.41 ms and 0) |
| C-5 | bug | S3 | (Linux) The loopback's `ready` is cleared only by a stream `Error`; while it is set the in-app reference is switched off. A loopback stream that stops delivering without an error (sink removed, a PipeWire restart: not checked what PipeWire reports there) leaves AEC3 fed from an empty ring and no fallback. | `K/media/aec_loopback.rs:407-424`, `:493-495`; `K/media/pipeline.rs:1062-1081` | S **Fixed: voice core: the echo canceller's reference off the voice thread, following the default, never a test's desktop (audit 2, C-15, C-4..C-7)** (PipeWire reports Streaming → Paused, then Error / Unconnected with `node.dont-fallback`; WirePlumber 0.5 moves an ordinary pinned stream to the default sink) |
| C-6 | missing | S3 | (Linux) The second stage's reference is the OS default sink as `pactl` named it when the stage started (`target.object` pinned); a later change of the OS default isn't followed (the default-change messages are never sent on Linux), so echo from the new default device isn't cancelled until a device or switch change restarts the loopbacks. | `K/media/aec_loopback.rs:118-127`, `:386-389`; `K/media/pipeline.rs:70-76`, `:631-639` | S **Fixed: voice core: the echo canceller's reference off the voice thread, following the default, never a test's desktop (audit 2, C-15, C-4..C-7)** (the live check is the owner's: HANDOFF §6) |
| C-7 | missing | S4 | A loopback that fails mid-session falls back to Decibell's own mix and is never tried again. | `K/media/pipeline.rs:1047-1061` | S **Fixed: voice core: the echo canceller's reference off the voice thread, following the default, never a test's desktop (audit 2, C-15, C-4..C-7)** |
| C-8 | differs | S4 | (Windows) The WASAPI loopback polls with a 5 ms sleep (up to two threads, about 200 wake-ups a second each, all session: not the device clock); on an idle endpoint it pads 10 ms of zeros per ≥ 15 ms, so AEC3 gets less render than capture; a mix format other than f32 / s16 / s32 is fed as zeros while marked ready. | `K/media/aec_loopback.rs:701-761`, `:739-743` | M **Fixed (the safe part): voice core: a WASAPI loopback whose mix format can't be read is not a reference (audit 2, C-8, the safe part)** — the polling is unchanged, its wake-ups are a Windows owner check |
| C-9 | question | S3 | (ears) With the whole system as the reference, a user on headphones playing a loud game feeds AEC3 a far end that never reaches the mic; whether AEC3's suppressor then dulls or ducks their own speech during double talk, with two AEC3 stages in series where two outputs are in use, can only be heard. On by default for new profiles. | `K/media/capture_chain.rs:701-880`; `K/config.rs:91-101` | — |
| C-10 | bug | S4 | Switching noise suppression mid-session crossfades over one 20 ms frame between signals with different delays: DeepFilterNet3's output is 1,440 samples (30 ms) late, the unprocessed path isn't, so Off ↔ Enhanced blends audio 30 ms apart (a repeated or skipped 30 ms at the switch; Standard ↔ Enhanced likewise by the difference). The click test of these toggles bounds the largest sample step only, which a time shift crossfaded over a frame doesn't produce (`K/media/click_tests.rs:891-922`). | `dfn3_rs-0.1.2/src/lib.rs:36`, `:158`; `K/media/capture_chain.rs:752-776`, `:777-796`, `:841-861` | M **Not fixed: the suppressors' delays differ by 10–30 ms and every switch mid-sentence repeats, skips or blends that much (a fade through silence or a switch deferred to a pause only changes which); described as a known limitation in `docs/FEATURES.md` 7.4, on the owner's listening list** |
| C-11 | bug | S4 | The output device callback allocates on every call when more than 8 peers are listed (the guards' `SmallVec<[_; 8]>` spills to the heap); a peer stays listed 5 s after its last packet, silent ones included. (Older than the owner's commits.) | `K/media/audio_device.rs:847-859`; `K/media/pipeline.rs:1604-1610` | S **Fixed: voice core: the output callback mixes any number of peers without allocating (audit 2, C-11)** |
| C-46 | bug | S2 | Found by the fix agent (`voice-echo-reference`; a new profile in Lounge, our input the monitor of our own output, both the test's sink): echo cancellation took our own interface sound (user_join, played into the session's output) out of our input in 1 run of 8 (−96 dB); in the other 7 it came through at −14 to −18 dB with echo cancellation on, against −6 to −17 dB with it off, over up to four plays. The reference is chosen as designed (the log's `AEC3 switched to system-wide speaker loopback`, its capture stream on the voice output's monitor; the cascaded stage when the voice output moves: both checked every run). The core's unit tests measure 64.9 dB of removal on synthetic material. Not found why; here too the output stream ran at 44,100 Hz on a 48 kHz sink. In the core: not changed. | `K/media/aec_reference.rs:100-190`; `K/media/capture_chain.rs`; self-test `voice-echo-reference` | M **Not a defect of the canceller (the rig), partly open: voice self-tests: echo cancellation measured in a room (audit 2, C-46)** — the rig's microphone was the output's own monitor, so the echo reached the capture as early as the system loopback's reference or before it, and it was measured while muted, when the microphone isn't processed at all. AEC3 cancels nothing whose reference comes even 5 ms after the echo (`aec_lateness_tests.rs`: 0–400 ms ahead 63.5–64.9 dB, 5 ms late 5.8 dB, 600 ms ahead 0.7 dB). `voice-echo-room` (unmuted, the echo through a loopback module): the old rig took out 3.3 dB at the median in one run and 58–83 in two others (a race); 20 and 60 ms late, 36–78 dB, every play after converging in five runs of six (one play short once); 150 ms late, 52–80 dB, but after converging the echo came back to about 16 dB removed in two runs of six: not explained (the core's sample-locked model of the same case converges and holds, delay hint or not). The 48 kHz stream case can't be made: the engine opens 44.1 kHz streams (the rate question in the hand-back). `voice-echo-reference` measures through a 60 ms room, unmuted: 10 of 10 (the median of the last four plays) |

## 7.5 Input modes

Verdict: voice activity (manual threshold or automatic), push to talk with the release delay, push to mute and
Studio Mode's manual threshold are wired as the row says; `voice-audio-tab` (auto sensitivity switched off first,
then the drag saves −15 dB; the "No push to talk key yet" hint; the meter in a call), `settings-audio-meter`,
`hotkeys-focused`, `hotkey-cli` and `join-type-to-focus-hotkeys` pass. Automatic sensitivity, on by default, never
runs in a self-test.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-12 | untested | S2 | No self-test runs a session or the mic test with automatic sensitivity on (the default): the gate opening on speech and not on clicks, the Auto / Active badge. The core's unit test steps the gate twice (one click frame, one speech frame) with made-up VAD values; `voice-audio-tab` and `settings-audio-meter` switch it off first. | `K/media/capture_chain.rs:1749-1760`; `G/decibell-voice/src/selftests.rs:1937-1945`; `G/decibell-settings/src/tabs/audio.rs:727-748` | M **Fixed (unit tests): core: test automatic sensitivity with the real detector (audit 2, C-12)** (`K/media/auto_sensitivity_tests.rs`); what the real detector lets through with Standard is the new finding C-42 (kept as an ignored test). The self-test part is not done here | **Self-test: voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`voice-auto-sensitivity`: typing at −24 dBFS peaks never opened the gate, speech did in each talkspurt (speaking, the badge Active), in a session and through the mic test)
| C-13 | question | S4 | With noise suppression Off there is no speech probability, so "automatic" becomes an adaptive RMS gate (the floor + 12 dB, clamped −50 … −24) whose noise floor creeps up toward speech level while the gate is closed; the switch's text still promises speech detection. | `K/media/capture_chain.rs:1049-1084`; `G/decibell-settings/src/tabs/audio.rs:988-992` | S **Measured (fix2, not changed):** in a quiet room 30 s of talking leave the threshold at or below −48.8 dB and every talkspurt opens it (no creep); but everything above the threshold opens it (typing 265–293 of 300 frames, a door 298), and a −40 dBFS fan that starts after silence holds it open for good (300 of 300; talking over it 93 % of frames sent, threshold stuck at −50 dB): the floor adapts only while the gate is closed (`K/media/auto_sensitivity_tests.rs`). **Decided a7, texts corrected, gate kept:** switch description and bar caption reflect loudness-only behaviour with suppression Off (`auto_sensitivity_description`, `sensitivity_caption`, `settings-audio-controls`); gate unchanged. |
| C-42 | question | S3 | Found by the fix agent (2026-12-04, `wip/fix2-voice-tests`, the real detector on synthetic material): with Standard noise suppression (RNNoise, the default) automatic sensitivity opens on a slammed door and on loud typing (−12 dBFS peaks, a keyboard close to a desk microphone): 56 and 179 of 300 frames sent in 6 s. RNNoise rates them as speech now and then (up to 0.99 and 0.90); one frame at ≥ 0.6 above −56 dBFS opens the gate, and what follows (≥ 0.35 above −60 dBFS) holds the 200 ms hangover. A −40 dBFS fan and typing at −24 dBFS peaks stay out; with Enhanced all four stay out (highest probabilities 0.20–0.90, no frame sent). FEATURES 7.5 says clicks and bumps stay out. The owner's feature to tune (the thresholds in `TxGate::step_with_vad`); nothing changed. | `K/media/capture_chain.rs:1069-1084`; ignored test `a_door_and_loud_typing_never_open_it_with_standard_noise_suppression` in `K/media/auto_sensitivity_tests.rs` | S | **Decided a7, texts corrected, gate kept:** FEATURES 7.5 states what Standard lets through and that Enhanced keeps them out; ignored test kept as the record.

## 7.6 Devices

Verdict: pickers, hot-plug, the separate stream output and Studio Mode's stereo capture (`build_input_stream_with_mode`)
are wired, and `voice-devices` and `settings-audio-meter` pass (the menus whole above the buttons, the output and the
input moved in the session, the separate stream output on and off, the lists following a device); "Default follows
the OS default" is the desktop's (Linux) or `default_device_watch` (Windows), which no test here may change;
stereo stream audio has no self-test.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-14 | untested | S3 | "Stereo stream audio" has no self-test (no self-test file mentions stereo); `voice-stream-audio` measures levels on one channel's worth, not L against R. Two channels of a null sink's monitor would show it. | `grep -i stereo` over every `selftests*.rs`: nothing | M | **Self-test: voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`voice-stream-stereo`: 440 / 660 Hz in both ears with the switch off, ~61 dB apart with it on, both again off). It found C-43 and C-44
| C-43 | bug | S3 | Found by the fix agent (2026-12-04, `wip/fix2-voice-ui-a`, `voice-stream-stereo`): "Stereo stream audio" saved on doesn't reach a new voice engine. The engine starts with it off (`K/media/pipeline.rs:451`) and nothing hands it the saved value when a session starts (`apply_voice_prefs` sends the processing switches, not this one; Electron's `applyVoicePrefs` didn't either), so every session plays stream audio in mono until the switch is clicked again. Measured: saved on, a new session, a stream of 440 Hz left / 660 Hz right: both ears −15.6 / −15.6 dB. The fix (send it in `apply_voice_prefs`) changes what is heard: the owner's to approve, with his listening check. | `G/decibell-model/src/actions/voice.rs` (`apply_voice_prefs`); `K/media/pipeline.rs:451`, `:804-806` | S **Fixed: model: a new voice engine gets "Stereo stream audio" with the other saved audio settings (audit 2, C-43)** (every Settings → Audio value listed with how a new session, call and rejoin start with it: only this one was missing; `voice-stream-stereo` asserts stereo from the start, 10 of 10) |
| C-44 | bug | S3 | Found by the fix agent (`voice-stream-stereo`, one run of two): switching "Stereo stream audio" on while a stream with sound plays can swap left and right for the rest of the session. The stream ring's format follows the switch separately at its producer (`K/media/pipeline.rs:1547-1548`, per tick) and at its consumer (`K/media/audio_device.rs:876-877`, per device callback) and nothing empties or realigns the ring at the switch, so an odd number of mono samples left in it shifts every later stereo pair by one sample. Measured: 440 Hz left / 660 Hz right came out 660 Hz left / 440 Hz right, 61 dB apart. (The voice rings read their flag under the ring's lock for exactly this; the stream ring doesn't.) In the core, and it changes what is heard: not fixed here. | `K/media/pipeline.rs:804-806`, `:1547-1548`; `K/media/audio_device.rs:876-877`, `:905-913` | S **Fixed: voice core: the stream ring changes layout faded and empty, and stereo rings are read a whole pair at a time (audit 2, C-44)** (before: ears swapped after 160 of 320 switch phases at 48 kHz, 111 of 294 at 44.1 kHz, a step at every switch; now none; `voice-stream-stereo` switches five times, 10 of 10) |
| C-15 | bug | S3 | Every voice self-test that leaves echo cancellation at its new default pins the voice output to the test's null sink, so on Linux the core asks `pactl` for the desktop's default sink and starts the cascaded loopback on it: the test client captures the monitor of the owner's real output device, against the tests' own rule ("the parent's null sink and its monitor, never the desktop's", `selftests.rs:608`). Product-wise it is the designed second stage: on Linux, whenever echo cancellation is on and the voice output is pinned to a device other than the default, the client captures the default sink's audio for the whole session. | `G/decibell-voice/src/selftests.rs:608-614` (devices pinned, AEC untouched); `K/media/aec_loopback.rs:97-127`, `:78-88`; `K/media/pipeline.rs:889-906`. Observed (read-only `pactl list source-outputs` every second during this audit's run): 352 one-second samples of a `decibell-aec-loopback` stream on that source between 15:48 and 16:05, from this audit's and the other auditors' test clients; e.g. the client of `people-voice-nickname` (pid 34541, `--check home-people-voice-nickname`) held two `decibell-aec-loopback` capture streams, one on source 60 = `alsa_output.usb-HP__Inc_HyperX_Cloud_Alpha_2_Wireless_…analog-stereo.monitor` (the desktop's default sink), one on the test sink's monitor; other auditors' test clients did the same | S **Fixed: voice core: the echo canceller's reference off the voice thread, following the default, never a test's desktop (audit 2, C-15, C-4..C-7)** (the voice group, 36 self-tests, passed with the guard on 2026-12-04: every stream of the app and of its headless peers on the test's sinks; a later commit, `voice tests: a stream's sound taps only the test's own sources, and the guard checks every tap link`, scopes the stream-audio tap to the test's own tones under `--check` and guards its links: `voice-stream-sound` 3 of 3) |

## 7.7 Per-user controls

Verdict: holds. `voice-user-gain` (the engine's gain 0 on the local mute, again on perf4's rejoin, 1 on unmute)
and `user-menu-moderation` pass; the owner's commits only added the spatial replay beside it (C-31). Left for the
owner: hearing the volume and the mute.

## 7.8 Self / server state

Verdict: mute / deafen and the moderator actions pass (`voice-member-drag`, `voice-mute`, `voice-two-streams`);
the by-decision rule passes too: in `voice-stream-audio` "perf4 server-muted by alice: its stream's sound plays on".
The relay drops a server-muted member's voice, Studio packets included, by packet type (`C/main.cpp:7523-7537`).
The no-SPEAK drawing has no self-test, though one could be made here.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-16 | untested | S3 | The panel's blocked mic ("You can't speak in this channel") has no self-test; a throwaway channel whose @everyone overwrite denies SPEAK (as `voice-stream-gate` does for STREAM) would show it. Unit `joining_without_speak_shows_us_suppressed` covers the model only. | `G/decibell-shell/src/user_panel.rs:293-297`, `:676-682` | M | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-no-speak`)

## 7.9 Encryption

Verdict: MLS per session, strict sealing, plaintext dropped in a channel: as before, with the owner's wider
anti-replay window (2,048 counters, wrap-aware) correct by reading. Two rules have unit tests only.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-17 | untested | S3 | "No keys → no voice" (a join with a locked or missing identity opens the passphrase prompt and joins nothing) and "plaintext media is ignored" have no self-test, only unit tests (`no_keys_no_voice`, `locked_keys_open_the_unlock_prompt_instead_of_voice`, `frame_crypto` tests). | `G/decibell-model/src/actions/voice.rs:260-293`; `K/media/pipeline.rs:1876-1882` | M | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-no-keys`: the locked and the missing identity; plaintext stream audio from a member through the relay, its picture played and its sound never; plaintext voice by the core's `what_reaches_a_jitter_buffer`, run)
| C-18 | untested | S4 | The replay window's edges aren't tested: a counter exactly 2,047 and 2,048 behind, a shift that crosses a 64-bit word, a jump ≥ 2,048 that clears the bitmap. The implementation reads correct. | `K/media/frame_crypto.rs:104-196`; test `:832-881` | S **Fixed: core: test the anti-replay window's edges against a reference model (audit 2, C-18)** (no defect: the window agrees with the model everywhere) |

## 7.10 Connection stats

Verdict: holds in the code; `voice-join` opens the popover (as model state) and sees it close with the session,
but no test reads the ping and loss history it draws.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-19 | untested | S4 | Nothing reads the popover's drawn ping and packet-loss history; `voice-join` checks only that the popover state is set and cleared. | `G/decibell-voice/src/selftests.rs` (check_join: "the latency readout opened the connection-stats popover") | S | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-stats-popover`)

## 7.11 Global hotkeys

Verdict: holds. `voice-hotkey-actions`, `hotkeys-focused`, `hotkeys-layout`, `hotkey-cli`, `settings-keybinds-record`,
`settings-keybind-mouse-guide` and `join-type-to-focus-hotkeys` pass; the owner's change to `run_action` (the PTT
cues, 7.16) keeps the press actions as they were and the core still emits only transitions
(`K/hotkeys/mod.rs:172-203`). Left for the owner: the GlobalShortcuts portal on KDE and GNOME Wayland with another
app focused, and Windows.

## 7.12 Music / Studio Mode

Verdict: built as the row says (stereo capture, `StereoCaptureChain`, `StereoTxGate`, `new_studio` encoder,
`FLAG_STEREO`, stereo receive and mix, badge, dimmed controls), but nothing of it runs in a self-test, the only
stereo-path tests are a chain test at unity gain and a mix test on pre-filled rings, and a toggle mid-talk cuts the
audio at every listener.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-20 | untested | S2 | No sample-exact test of the Studio path end to end (stereo capture → `StereoCaptureChain` → `StereoTxGate` → `StereoOpusEncoder` → `FLAG_STEREO` packet → `on_voice_datagram` → stereo decoder → `push_stereo_voice_frame` → `OutputMix`). The chain test compares samples at gain 1.0, where `process_raw` returns before touching them; the mix test feeds rings by hand and allows 0.01 of error; no test sets `FLAG_STEREO` on a datagram or drives `drain_peer_voice`'s stereo branch. CLAUDE.md's audio rule (sample-exact test and the owner's listening test) is unmet. | `K/media/capture_chain.rs:1457-1461` (early return), `:1942-1993`; `K/media/audio_device.rs:1523-1559`; `K/media/pipeline.rs:2031-2151` (stereo receive branch; the receive tests use mono only, `:3154`) | M **Fixed (the core's sample-exact test): core: sample-exact tests of Studio Mode and spatial audio end to end (audit 2, C-20, C-27)** (`K/media/studio_path_tests.rs`; the self-tests are the client-tests agent's) |
| C-21 | bug | S3 | Studio Mode switched while talking: the talkspurt isn't closed on the wire (`tx_gate.cut()`'s result is ignored, where an input-device change sends the closing silence frame), the capture device is closed and reopened, and at every listener without spatial audio the first packet with the other flag empties that peer's playback ring under its lock with no fade-out (then fades the next frame in): a cut, audible as a click, at the toggle. (With spatial audio on the ring is stereo either way and isn't emptied; the decoder still changes mid-stream to a fresh one.) | `K/media/pipeline.rs:936` vs `:688-703`; `:938-961`; `K/media/pipeline.rs:1927`, `:1973` → `K/media/peer.rs:210-235` (ring drained `:227-229`) | M **Fixed: voice core: Studio Mode and Spatial Audio switch without a cut; Studio Mode from the first open; oversize frames logged (audit 2, C-21, C-28, C-22, C-23, C-24)** **Review (`audit2-verify.md` C-21): each line of the switch now has the case that fails without it** (`layout_rate_tests.rs`: a lost closing frame, no closing frame, a change during concealment, which also found the conceal frame starting from full level after the concealment had faded, fixed; the talker's half is the loop's own `studio_switch`) |
| C-22 | bug | S4 | With Studio Mode saved on, every session opens the microphone twice: the engine starts mono (it doesn't read the setting), then `apply_voice_prefs`' `set_studio_mode` closes and reopens the device as stereo a moment later. | `K/media/pipeline.rs:401-415` (first open, mono), `:932-961`; `G/decibell-model/src/actions/voice.rs:425-429` | M **Fixed: voice core: Studio Mode and Spatial Audio switch without a cut; Studio Mode from the first open; oversize frames logged (audit 2, C-21, C-28, C-22, C-23, C-24)** |
| C-23 | bug | S4 | If `StereoOpusEncoder::new_studio` fails, the capture stream has already been reopened in stereo, `studio_mode` goes back to false and the mono chain then reads interleaved L/R pairs as mono samples (garbled, double length); the user panel still shows STUDIO (it shows the setting, not the engine). Unlikely (only a libopus init failure). | `K/media/pipeline.rs:943-979`; `G/decibell-shell/src/user_panel.rs:392-410` | S **Fixed: voice core: Studio Mode and Spatial Audio switch without a cut; Studio Mode from the first open; oversize frames logged (audit 2, C-21, C-28, C-22, C-23, C-24)** |
| C-24 | question | S3 | In a voice channel every packet is sealed: 28 bytes of seal plus the flags byte must fit the 1,200-byte payload, so Opus frames of 1,172 to 1,199 bytes (the encoder's buffer allows 1,199) are dropped without a log. Studio Mode at 320 kbps averages 800 B a frame with unconstrained VBR at complexity 10 in `Application::Audio`; whether its peak frames reach 1,172 B was not measured and nothing tests it. | `K/media/codec.rs:14`, `:109-120`; `K/media/packet.rs:18`, `:61-67`; `K/media/frame_crypto.rs:55`, `:412-426`; `K/media/pipeline.rs:1211`, `:1370-1381` | S **Fixed: voice core: Studio Mode and Spatial Audio switch without a cut; Studio Mode from the first open; oversize frames logged (audit 2, C-21, C-28, C-22, C-23, C-24)** (measured: at most 1,014 B of the 1,171; not bounded, oversize frames logged) |
| C-25 | bug | S3 | In Studio Mode the auto-sensitivity switch is drawn dimmed and reads off, but it still takes clicks: each click flips the hidden saved value and the switch stays off (no visible change). The echo-cancellation, noise-suppression and gain-control controls are dimmed and stay live too (the row says only "drawn dimmed"): question for the owner whether they should be disabled. | `G/decibell-settings/src/tabs/audio.rs:984-996`, `:1027-1044` | S | **Fixed (the auto-sensitivity switch): settings audio: the dimmed auto-sensitivity switch is inert in Studio Mode; the Reset links are tab stops (audit 2, C-25 first half, D-20)** (`auto_sensitivity_toggled`; `voice-studio` clicks it twice in Studio Mode and the saved value stays). **Fixed (the three dimmed processing controls, owner decision a3):** `processing_change` gates Echo Cancellation, Noise Suppression and Automatic Gain Control while Studio Mode is on; unit test `the_processing_controls_change_nothing_in_studio_mode` and extended `voice-studio`.
| C-26 | untested | S3 | No self-test for any rule of the row: the switch reaching the engine at once in a session, packets flagged stereo, another client hearing L/R, the bypasses, the STUDIO badge, the dimmed controls. (No self-test file mentions studio, spatial, clipping, muted speech, PTT cues or the privacy code: `grep` over every `selftests*.rs`.) | `G/decibell-voice/src/selftests.rs`, `G/decibell-settings/src/selftests.rs` | M | **Self-test: voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`voice-studio`: the switch reaches the engine in ~0.1 s, the STUDIO badge, echo cancellation's loopback closed (the processing out of the path), the controls drawn dimmed; perf4 hears 440 Hz left and 660 Hz right ~70 dB apart at the level played, ±0.1 dB: a client decodes stereo only for a packet flagged so; off again, all back)

## 7.13 Spatial audio

Verdict: the spatializer, the popover, the saved positions and the default arc are built as described (the model
sends the arc positions to the core, so what is heard matches the stage); nothing of it has a self-test or a
sample-exact test, and turning it on or off in a session cuts every voice.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-27 | untested | S2 | No sample-exact test of the spatial path (`process_mono_to_stereo` and `process_stereo_in_place` inside `drain_peer_voice`, then the stereo ring and the mix); the only receive tests run with `spatial_enabled: false`; the spatializer's unit test checks level ratios (L > 2.5 × R, near > 1.5 × far, front > 1.25 × back at 6 kHz), not samples, ITD or the 26 ms glide. No self-test opens the popover, drags, double-clicks, resets or flips either switch. Audio rule unmet. | `K/media/spatial.rs:238-273`; `K/media/pipeline.rs:2142-2144`, `:2308-2314`, `:3154-3155` | M **Fixed (the core's sample-exact tests): core: sample-exact tests of Studio Mode and spatial audio end to end (audit 2, C-20, C-27)** (`K/media/spatial_path_tests.rs`; the popover's self-test is the client-tests agent's) | **Self-test (the popover): voice and settings self-tests: Studio Mode, stereo stream audio, Spatial Audio, automatic sensitivity, the echo reference, Settings → Audio's controls (audit 2, C-26, C-14, C-27, C-12, C-3, D-19, D-20)** (`voice-spatial`: the dock's button, the switch, drags, click, keyboard, double click, Reset, Settings' switch, a restart: all pass; what the ears hear fails after a switch in a session: C-45)
| C-28 | bug | S3 | Turning Spatial Audio on or off in a session switches every peer's ring between mono and stereo by emptying it under its lock with no fade-out: a cut (click) in everyone who is talking at that moment. | `K/media/pipeline.rs:1006-1013` → `K/media/peer.rs:210-235` | M **Fixed: voice core: Studio Mode and Spatial Audio switch without a cut; Studio Mode from the first open; oversize frames logged (audit 2, C-21, C-28, C-22, C-23, C-24)** **Review: each line of the switch with the case that fails without it** (`layout_rate_tests.rs`, `layout_click_tests.rs`; found and fixed: a Studio talker's ring kept at a Spatial switch, the fade-out cut at 44.1 kHz) |
| C-29 | bug | S4 | A plain click on a node (no drag) moves that person so the node's centre lands under the pointer (up to 15 px, 0.14 of the radius) and saves a position, which then shows Reset; the first click of a double click does the same before the second resets it. | `G/decibell-voice/src/spatial.rs:304-317` | S | **Fixed: voice spatial stage: a click moves nothing, a drag keeps its grab and saves once, positions only while on and only what changed, nodes by keyboard (audit 2, C-29, C-30, C-31, C-32)**
| C-30 | differs | S4 | Every mouse move of a drag writes the settings (observers app-wide notified) and spawns a core call that becomes a control message and a `String` allocation on the voice thread: one per pointer-move event GPUI delivers (not measured how many a second; nothing throttles them). (The disk write is debounced.) | `G/decibell-voice/src/spatial.rs:346-353` → `G/decibell-model/src/actions/voice.rs:647-663`; `K/media/pipeline.rs:1015-1018` | S | **Fixed: voice spatial stage: a click moves nothing, a drag keeps its grab and saves once, positions only while on and only what changed, nodes by keyboard (audit 2, C-29, C-30, C-31, C-32)** (`voice-spatial`: 3 places handed over across 6 frames for 30 pointer moves, 0 settings writes during the drag, 1 at the release)
| C-31 | differs | S4 | Every roster event of the connected channel sends one `set_user_spatial_position` per participant, also while Spatial Audio is off. | `G/decibell-model/src/events/voice.rs:63` → `G/decibell-model/src/actions/voice.rs:580-628` | S | **Fixed: voice spatial stage: a click moves nothing, a drag keeps its grab and saves once, positions only while on and only what changed, nodes by keyboard (audit 2, C-29, C-30, C-31, C-32)**
| C-32 | missing | S4 | The stage has no keyboard access: the nodes take no focus, so nobody can place a person without a pointer. | `G/decibell-voice/src/spatial.rs:274-319` | M | **Fixed: voice spatial stage: a click moves nothing, a drag keeps its grab and saves once, positions only while on and only what changed, nodes by keyboard (audit 2, C-29, C-30, C-31, C-32)**
| C-33 | question | S4 | A stereo (Studio) sender placed to one side: each ear's processing is applied to the matching input channel, so the far ear gets the source's other channel delayed and attenuated, and most of that channel is lost at hard pan rather than the stereo image being moved. Intended? | `K/media/spatial.rs:115-170`, `:183-189` | S | **Answered by the owner (a6) and built:** `spatial_ignore_studio_mode` (default on: heard stereo as sent and hidden from the stage; off: folded to mono `(L + R) * 0.5` via `process_stereo_folded_in_place` and placed); `voice_user_studio_mode` event, sample-exact + click tests, and `voice-spatial-studio`.
| C-45 | bug | S2 | Found by the fix agent (`voice-spatial`; perf4 talking a steady 500 Hz tone, unprocessed; our ears read from the test sink): after Spatial Audio is switched in a session while someone talks, that person's voice can stay wrong until the session ends. Before: the tone at −13.4 dBFS in each ear. After some switch (in each of six runs; once the very first, once only a later one): −45 to −65 dBFS at 500 Hz, still so seconds later and through later placements (which still panned the right way, 12–13 dB between the ears) and once with the switch back off, while the broadband level stays at −26 to −29 dBFS: the sound is there, no longer at the tone's frequency (nor at 250 or 1,000 Hz), so a pitch or rate error is suspected; the session's output stream ran at 44,100 Hz on a 48 kHz null sink. A session that starts with it on was right (−12.8 dB to the right, the restart run). Engine log at the switch: `Spatial audio enabled=true`, the ring holding 2,688–3,514 samples, no underrun. Cause not found (the switch is C-28's fade-out / wait / fade-in and a ring re-laid in stereo, resampled for a 44.1 kHz device). In the core, and it changes what is heard: not fixed here. | `K/media/peer.rs:254-290`, `:317-342`, `:427-470`; `K/media/pipeline.rs:1996-2011`; self-test `voice-spatial` (it now names the loudest frequency when the tone reads low) | M **Not a defect (the receive path): voice core: layout switches at 44.1 kHz and every line of the Studio Mode / Spatial Audio switch under a test (audit 2, C-45, C-21, C-28)** — switched either way at 48 or 44.1 kHz the peer plays exactly a path started in the new layout; the tone went at the talker: the voice encoder coded a steady tone as background noise (DTX) after a second (DTX is off since owner decision a9; test renamed `a_steady_tone_is_coded_as_it_is`), the self-test's talker now swings its level. Fixed on the way: at 44.1 kHz the fade-out before a switch was cut half way (a step 2.3× the tone's), stale resampler / Studio decoder state, a Studio talker's ring kept at a switch, a change during concealment. `voice-spatial` passes 10 of 10 |

## 7.14 "You're muted"

Verdict: the detector (4 of 6 frames ≥ −36 dBFS after the 80 Hz filter, 3 s shown, 60 s quiet, reset on unmute,
deafen and leave) and the bubble (user panel, fullscreen bar, click unmutes) match the row; the UI has no
self-test.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-34 | untested | S3 | No self-test of the bubble: shown over the user panel's mute button when muted speech is heard, gone after 3 s, not again for 60 s, cleared by unmute / deafen / leave, a click unmuting, hidden without SPEAK. A tone played into a null-sink microphone while muted would drive the real detector. Unit tests cover the detector and the model's flag only. | `K/media/capture_chain.rs:1863-1940`; `G/decibell-model/src/live/tests.rs:922-956` | M | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-muted-bubble`, and `voice-no-speak` for the SPEAK rule; the 60 s's end is the core's unit test, run)
| C-35 | question | S4 | The fullscreen stream bar shows the bubble without the no-SPEAK check the user panel makes (recorded in FEATURES as fact, not as a decision). | `G/decibell-voice/src/focus.rs:762-763` vs `G/decibell-shell/src/user_panel.rs:294-297` | S | **Fixed (owner decision a4):** shared `decibell_shell::speak_blocked` and `shows_muted_bubble` govern both `UserPanel` and `FocusView`; `the_muted_bubble_needs_speak` unit test and updated `voice-fullscreen-bubble` step 1.

## 7.15 Clipping indicator

Verdict: the detector (≥ 3 samples of a 20 ms frame at full scale, 1.5 s hold, nothing while muted) and the red
meter and badge in Settings → Audio match the row; no self-test shows them.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-36 | untested | S3 | No self-test draws the red meter or the Clipping badge (a full-scale tone into a null-sink microphone, during the mic test and in a session, would), nor checks that nothing shows while muted. | `G/decibell-settings/src/tabs/audio.rs:711-726`, `:780-786`; unit tests `K/media/capture_chain.rs:1838-1861`, `G/decibell-model/src/live/tests.rs:945-955` | M | **Fixed (the badge): settings tests: the Clipping badge on a null-sink microphone; a self-test's mic test reports clipping and the gate (audit 2, C-36)** (`settings-audio-clipping`; the red fill isn't read: no probe on it in `tabs/audio.rs`) **The meter's red fill too: voice tests: mute and deafen set explicitly; the meter's red fill read by settings-audio-clipping (audit 2, C-36); where a spatial tone went** (an `audio-meter-fill` probe; `settings-audio-clipping` reads it red in the mic test and in Lounge, not after the hold, at half scale or while muted: 2 passes)
| C-37 | differs | S4 | A raw sample ≥ 32,700 counts as clipping whatever the Input Volume (the gain is taken as at least 1.0), while the row says "reach full scale after Input Volume". Arguably right (the converter clipped), but the row and the badge's advice ("lower Input Volume") don't fit that case. In Studio Mode the three samples are counted over 1,920 interleaved samples, in voice over 960. | `K/media/capture_chain.rs:1203-1222`; `K/media/pipeline.rs:1132-1133` | S | **Fixed (owner decision a5):** counting kept (documented in `ClipDetector` and core test at gain 0.5); badge tooltip (`clipping_tip`) adapts to `input_volume > 1.0`, FEATURES 7.15 updated, `the_clipping_tip_follows_input_volume` and extended `settings-audio-clipping` added.

## 7.16 Push-to-talk sounds

Verdict: the chirps (34 ms, rising 680 → 960 Hz, falling 880 → 580 Hz), the switch (on by default) and the rules
(push to talk only in push-to-talk mode, push to mute either way round, not muted / deafened / outside a session,
at the key's transition, not after the release delay) match the row; no self-test.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-38 | untested | S3 | No self-test: the Settings switch, a bound key in a live session playing the chirp into the session's output (`voice-cues` records cues and could). The unit test covers the switch off and muted only; deafened, outside a session and push to talk in voice-activity mode are not tested (PARITY's evidence cell claimed them). | `G/decibell-model/src/live/tests.rs:860-920`; rules at `G/decibell-model/src/actions/hotkeys.rs:61-91` | S | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-ptt-cues`, a DM call included)

## 7.17 Voice privacy code

Verdict: the code (SHA-256 over the channel id and MLS `epoch_authenticator`, four groups of five digits) is
correct by reading and equal across members in the core test; the badge's tooltip, copy and toast match the row;
the periodic self-update runs every 15:00 + (uid mod 60) × 2 s. Nothing of it is in a self-test.

| id | kind | sev | what | evidence | fix |
|---|---|---|---|---|---|
| C-39 | untested | S3 | No self-test: the tooltip's code once ready, a click copying it and the toast, two members of a session showing the same code, a join or leave changing it, the periodic update. | `G/decibell-voice/src/pane.rs:597-666`; core test `K/e2ee/group.rs:1081` (read, not run) | M | **Fixed: voice tests: the muted bubble, push-to-talk cues, the stats popover, the privacy code, no SPEAK, no keys and the grid seen working (audit 2, C-34, C-38, C-19, C-39, C-16, C-17, C-2)** (`voice-privacy-code`; the periodic update by the core's unit test, run)
| C-40 | untested | S3 | What listeners hear at an epoch change, now also every 15–17 minutes per member in a static call: the committer gets its success reply before the server broadcasts the commit and seals with the new epoch at once, while a receiver drops every packet of an epoch it has not merged yet (only the current and the previous epoch open). Not measured; nothing tests the media across an epoch change. | `C/main.cpp:1750-1759`; `K/e2ee/group.rs:686-687`, `:880-889`; `K/media/frame_crypto.rs:330-342` | M **Fixed: core: keep sealing with the previous epoch for 500 ms after our own self-update (audit 2, C-40); core: every member keeps sealing with its epoch for 500 ms after a commit that removes nobody (audit 2, C-40)** (measured through the real driver, three members, voice and video, merging 0–10 packets apart: before, a member lost the committer's packets and every earlier merger's until it merged, 2 items per packet per pair; after, none, also with two commits inside one grace (receivers now keep two past epochs for 2 s each). A removal still switches at once. Left as it was: a joiner's own first packets until each member merges its join; new cost: a joiner hears each member from that member's merge + 500 ms. Spec note 2026-12-04 with the local-stack merge spread; owner: "listen across a periodic key update", HANDOFF §6) |
| C-41 | missing | S4 | The badge's copy is mouse-only: the badge takes no keyboard focus. | `G/decibell-voice/src/pane.rs:643-665` | S | **Fixed: voice: the privacy code's badge is a tab stop that Enter / Space copy (audit 2, C-41)**
