# Voice sound: a9 (DTX off), a10 (48 kHz on Linux), a6 (Studio Mode senders in spatial audio)

Implementation notes for three of the owner's decisions of 2026-12-05 (`gpui-client/HANDOFF.md` §6 (a)). Read
against branch `gpui-client` at `0836a57e`. Paths are from the repository root. "The core" is
`crates/decibell-core`; "the client" is `gpui-client/`. All three change what is heard, so each needs its
sample-exact tests in the same commit and then the owner's own listening test; nobody else may say it sounds
right.

---

## a9. Opus DTX off in normal voice

**Decided.** The voice encoder stops using Opus DTX (discontinuous transmission), so "whatever passes the gate is
coded as it is" (HANDOFF §6 a9): a held note, a hum or room tone that passes the transmit gate is sent as sound,
no longer replaced by comfort noise after about a second. Then the owner repeats listening test b1.

**Today.**

- `crates/decibell-core/src/media/codec.rs:45-46`: `OpusEncoder::new` (the encoder for every mono voice frame, in
  channels and in DM calls alike: both run `pipeline::run_audio_pipeline`, called once from
  `crates/decibell-core/src/media/mod.rs:418`) calls `encoder.set_dtx(true)`. Studio Mode's encoder already has
  it off (`codec.rs:116-117`, `StereoOpusEncoder::new_studio`); the stream-audio encoder `StereoOpusEncoder::new`
  (`codec.rs:94-104`) never sets it, so libopus's default (off) applies there.
- The encoder is VBR: `OpusEncoder::new` never calls `set_vbr`, and libopus defaults to constrained VBR (the copy
  of libopus bundled in the `audiopus_sys` 0.2.2 crate, outside this repository, documents "VBR (default)" and
  "Constrained VBR (default)" in its `opus/include/opus_defines.h`, and "Disable DTX (default)"). So a frame of
  digital silence is coded small but, without DTX, never as the 1-byte table-of-contents frame DTX emits.
- What the encoder is handed while the gate is closed (`pipeline.rs`, normal voice):
  - the gate's hang (`capture_chain.rs:978`, `GATE_HANG_FRAMES` = 10 frames, 200 ms) still transmits voice frames;
  - then three tail frames (`capture_chain.rs:982`, `GATE_TAIL_FRAMES` = 3, 60 ms): real audio faded to zero,
    silence-flagged (`pipeline.rs:1415-1417`) but encoded with `encode`, not `encode_silence`
    (`pipeline.rs:1421`, `:1428-1429`);
  - then one keepalive per `KEEPALIVE_INTERVAL` = 500 ms (`pipeline.rs:647`, decided at `:1402-1404`), encoded
    with `encoder.encode_silence` (`pipeline.rs:1430-1432`; `codec.rs:65-71`, 960 zero samples), flagged
    `FLAG_SILENCE` (`pipeline.rs:198`). The comment at `pipeline.rs:1424-1426` says "true silence for keepalives
    so nothing leaks and Opus DTX keeps them tiny".
  - Muted: the same (the gate is forced shut). No microphone: one keepalive per 500 ms flagged
    `FLAG_MUTED | FLAG_SILENCE` (`pipeline.rs:1455-1473`).
  - A device change or a Studio Mode switch mid-word sends one `talkspurt_end_frame` (`pipeline.rs:269-284`,
    used at `:863-874` and inside `studio_switch`, `:310-340`), also `encode_silence`.
- What the receiver does with those frames: a silence-flagged frame that arrives while the peer's jitter buffer
  is idle and empty is consumed without being decoded (`crates/decibell-core/src/media/jitter.rs:354-362`);
  flagged frames never feed the jitter estimate (`jitter.rs:259-285`); a flagged frame that follows a voice frame
  the receiver already faded out is played as zeros (`pipeline.rs:2289-2298`, stereo `:2149-2152`). So the
  content and size of keepalives never reach anyone's ears; only their count and size on the wire matter.
- Tests that mention DTX:
  - `crates/decibell-core/src/media/layout_rate_tests.rs:222-259`, `a_steady_tone_is_coded_as_background_noise`,
    **asserts DTX's behaviour**: a steady 500 Hz tone at −12 dBFS through `OpusEncoder::new(64 kbps)` becomes
    packets of at most 3 Opus bytes and comfort noise after the first second (`at_tone < -35.0 && rms > -40.0 &&
    tiny >= 40`, `:252-255`), while the "swung" tone stays voice. Its module doc says the same (`:13-16`).
  - `crates/decibell-core/src/media/click_tests.rs:34-40`: the talker `talker()` swings its level at 3 Hz
    because "after 800 ms the encoder's voice detector calls it background noise and stops coding it (DTX)". A
    workaround, no assertion on DTX.
  - `layout_rate_tests.rs:72-78`, `swung_tone`: the same workaround, used by `voice_packets` (`:205-220`) for the
    spatial and Studio switch tests.
  - `crates/decibell-core/src/media/voice_sim_tests.rs:400-434`, `wire_sizes::print_legacy_silence_frame_sizes`:
    prints frame sizes ("repeated silence (DTX)"), asserts nothing.
  - `gpui-client/crates/decibell-harness/src/test_signals.rs:50-53` (`speechlike_sine`) and
    `gpui-client/crates/decibell-voice/src/selftests/spatial.rs:1-5`: the self-test `voice-spatial`'s talker swings
    its tone for the same reason.
  - `crates/decibell-core/src/media/studio_size_tests.rs:84-121`,
    `no_frame_of_hard_material_is_too_large_for_a_sealed_packet`, runs the mono voice encoder at 320 kbps over
    60 s of white noise and dense tones and asserts no frame exceeds a sealed packet. With DTX on, steady noise may
    have been DTX'd after a second; with DTX off it is coded at full rate for the whole minute. It does not
    mention DTX, but its result depends on it.
- The sample-exact receive tests (`voice_test_support.rs`, `studio_path_tests.rs`, `spatial_path_tests.rs`,
  `epoch_path_tests.rs`) compare the played samples with libopus's own decode of the same packets, whatever those
  packets are: they do not depend on DTX. `capture_chain.rs`'s pinned hashes (`:1790-1801`) are of the capture
  chain before the encoder: unaffected.

**Change.**

1. `OpusEncoder::new` creates the encoder with DTX off. Nothing else about it changes (bitrate, complexity 5,
   in-band FEC, the adaptive loss percentage).
2. For any frame passed to `OpusEncoder::encode` (voice, the hang, the tail, the pre-roll), the encoder never
   returns a frame of 3 bytes or fewer (the DTX frames the current test counts as `p.len() <= 4` including the
   flags byte).
3. A steady 500 Hz tone at −12 dBFS sent for 10 s through `OpusEncoder::new(64_000)` and decoded by libopus has
   its 500 Hz component above −17 dBFS in every one-second window (the threshold the current test uses for "coded
   as voice", `layout_rate_tests.rs:250`), exactly as the swung tone does today.
4. Keepalives, tail frames and the talkspurt-end frame keep being sent exactly as today: same moments, same flags,
   still `encode_silence` (true silence, so nothing of the microphone leaks into a keepalive). Each keepalive is
   now a VBR-coded frame of digital silence instead of a DTX frame. Cost: two per second while the gate is shut.
   The size must be measured (step 4 below); whatever it is, it is bounded by the per-frame budget of the
   channel's bitrate (160 bytes at 64 kbps, 800 bytes at the 320 kbps ceiling), so at most about 0.3 KB/s at
   64 kbps. Nothing on the receiving side changes: the receiver never decodes an idle keepalive and plays a
   post-fade flagged frame as zeros (above).
5. While the gate is open, steady sound (a held note, hum, a fan under a low manual threshold, breath and room
   tone during the 200 ms hang) is now coded at the channel's bitrate instead of dropping to DTX frames. That is
   the decision; no resource target is about network bytes, and the encoder's CPU per frame is not measurably
   different.

**Where and how.**

1. `crates/decibell-core/src/media/codec.rs:45-46`: replace the DTX lines with
   `let _ = encoder.set_dtx(false);` and a comment saying why (owner, 2026-12-05, a9: whatever passes the gate is
   coded as it is; a held tone or hum is no longer replaced by comfort noise). Keep the explicit call rather than
   relying on the default, so the intent is visible next to Studio Mode's (`:117`).
2. `crates/decibell-core/src/media/pipeline.rs:1424-1426`: rewrite the comment: real audio for voice and tail
   frames, true silence for keepalives so nothing leaks; drop "and Opus DTX keeps them tiny" and say the
   keepalive is one VBR frame of digital silence twice a second (give the measured size from step 4). No code
   change in the send block.
3. Comments that explain the swung test signals: `click_tests.rs:34-36`, `layout_rate_tests.rs:13-16` and
   `:72-73`, `gpui-client/crates/decibell-harness/src/test_signals.rs:50-53`,
   `gpui-client/crates/decibell-voice/src/selftests/spatial.rs:3-4`. Keep the signals
   as they are (changing them changes the measured numbers the tests and the audit reports recorded, for no gain);
   say the swing was needed while the voice encoder used DTX (until a9) and is kept so the recorded measurements
   stay comparable.
4. Measure the keepalive size before writing any bound: run
   `voice_sim_tests::wire_sizes::print_legacy_silence_frame_sizes` (it prints speech, quiet and 20 silence frame
   sizes from one encoder) at 64 kbps before and after step 1, and once more with the encoder at
   `MAX_BITRATE_BPS`. Then turn it into an assertion (Tests, below). On Linux, `audiopus_sys` links the libopus
   that `pkg-config` finds and otherwise builds its bundled copy (its `build.rs`, `main`); Windows builds the
   bundled one: leave room in the bound for both.
5. `layout_rate_tests.rs:222-259`: rewrite the DTX test (Tests, below).
6. Text elsewhere: the Studio Mode setting's description "(Opus Audio, complexity 10, no DTX)"
   (`gpui-client/crates/decibell-settings/src/tabs/audio.rs:1045`), `crates/decibell-core/src/config.rs:68-69`,
   `pipeline.rs:63` stay true and may stay; see Open points.

**Tests.**

Existing, must still pass unchanged (run the core's whole `cargo test --lib`, through
`gpui-client/tools/heavy.sh`):

- `click_tests.rs` (all), `layout_click_tests.rs`, `layout_rate_tests.rs` (all but the rewritten one),
  `studio_path_tests.rs`, `spatial_path_tests.rs`, `epoch_path_tests.rs`, `mix_peers_tests.rs`,
  `jitter.rs`'s tests, `pipeline.rs`'s `three_talking_peers_allocate_nothing_in_steady_state` and
  `new_receive_path_gives_the_old_pcm` (steady tones through `OpusEncoder::new`: they get easier, not harder).
- `voice_sim_tests.rs`: `ring_paced_receiver_never_starves`, `no_plc_right_after_onset_on_clean_link`,
  `wall_clock_pacing_with_gated_sender_splices_zeros`. They measure pacing, not codec content, and should pass;
  if one fails, find out why before touching an assertion.
- `studio_size_tests.rs`, `no_frame_of_hard_material_is_too_large_for_a_sealed_packet`: now the real check that a
  minute of steady white noise at 320 kbps, coded in full, never makes a frame a sealed packet can't hold. If it
  fails, stop and report to the owner (a frame that doesn't fit is dropped, `pipeline.rs:1438-1442`); do not bound
  the encoder (the comment at `pipeline.rs:202-209` says why that was rejected).

New or rewritten (core, `crates/decibell-core/src/media/`):

- `layout_rate_tests.rs`: replace `a_steady_tone_is_coded_as_background_noise` with
  `a_steady_tone_is_coded_as_it_is`: the same loop over "steady" and "swung", the same printout, and for both
  signals in every second after the first: `at_tone > -17.0 && tiny == 0`. Its doc says what changed (a9) and that
  it was the DTX record of C-45.
- A sample-exact one, beside `studio_path_tests.rs`'s mono half or in a new `dtx_tests.rs` using
  `voice_test_support`: `a_held_tone_plays_as_sent`. A mono talkspurt of 500 frames (10 s) of the steady 500 Hz
  tone at −12 dBFS from `encode_talkspurt(false, 500, …)` (`voice_test_support.rs:353`, which uses
  `OpusEncoder::new(64_000)`), through a `Listener` (plain, then sealed), its played run (`played_run`) equal to
  the reference built as `studio_path_tests.rs:228-243` (`ring_ref`: `shaped_frames` of libopus's decode, the
  gain) with `assert_frames_eq` (no tolerance); and from what was played, the 500 Hz level of every second within
  1 dB of the first second's (a Goertzel like `layout_rate_tests.rs:54-65`).
- `voice_sim_tests.rs`: turn `print_legacy_silence_frame_sizes` into `keepalives_stay_small_without_dtx` (keep
  the printout): after 50 speech frames, 20 `encode_silence` frames, each at most the bound found in step 4 (the
  largest measured, rounded up generously) and each more than 3 bytes; at 64 kbps and at `MAX_BITRATE_BPS`. Its
  doc: what a keepalive costs on the wire, twice a second.

Self-tests: no new one. `voice-spatial` and `voice-studio` keep passing (they don't depend on DTX).

Listening: the owner repeats **HANDOFF §6 b1** (all steps). Add a step to b1 for this decision: "B holds a note or
hums for five seconds, and once with a fan running and a manual threshold low enough to let it through: A hears the
note or the fan as it is to the end, never turning into a soft hiss after about a second; the end of each word
still fades."

**Documents.**

- `docs/FEATURES.md` row "Audio processing" (7.4, line 129): after "Opus at the channel's bitrate (≤ 320 kbps)"
  add "without DTX (owner, 2026-12-05): whatever passes the gate is coded as it is, so a held note or a hum is
  heard as itself, not replaced by comfort noise; while the gate is shut a keepalive of coded silence goes out
  twice a second (about N bytes)" with the measured N.
- `gpui-client/PARITY.md` row 7.4 (line 139): drop the "**Missing** … a9 …" clause, add the new tests'
  names (`a_steady_tone_is_coded_as_it_is`, `a_held_tone_plays_as_sent`, `keepalives_stay_small_without_dtx`);
  keep "**Owner:** HANDOFF §6 b1 …". Row 7.13 (line 148) names `a_steady_tone_is_coded_as_background_noise`:
  rename it there.
- `gpui-client/HANDOFF.md` §6 a9 (line 1761): mark it built (commit, tests); §6 b1 (line 1859): the new step above.
- `ARCHITECTURE.md:524-529` ("Voice is 48 kHz Opus, 20 ms frames …"): add "no DTX".
- `gpui-client/docs/audit2-c.md` row C-45 (line 237) says the tone went "(DTX)": add that DTX is off since a9.

**Traps.**

- The audio rule: this changes what is heard (steady sound no longer turns into comfort noise). The sample-exact
  test and b1 are both required before it counts; nobody may claim it sounds right.
- Don't touch when frames are sent: the gate, the hang, the tail, the keepalive interval and the flags stay as
  they are. Only the encoder's setting changes.
- Don't send keepalives with real microphone samples to "make them useful": `encode_silence` is what keeps a
  muted or gated microphone from leaking.
- Don't tune thresholds in the rewritten tests to make them pass: if a steady tone still drops without DTX
  (libopus's own activity detection lowering the rate for a "noise-like" frame), that is a finding for the
  owner, not a test to loosen.
- Studio Mode's encoder and the stream-audio encoder are already DTX-free; don't change them.
- Older clients (Electron 0.9.4) receive these frames unchanged in kind: nothing on the wire changes but sizes.

**Open points.**

- The Studio Mode setting's text "(Opus Audio, complexity 10, no DTX)" (`audio.rs:1045`, FEATURES 7.12): still
  true, but "no DTX" no longer sets Studio Mode apart. Recommendation: leave it (true, and the owner chose that
  text's details before); dropping "no DTX" is equally fine.

**Size.** Small: one line of code; the work is two new tests, one rewritten test, comments, and b1.

---

## a10. Linux audio streams prefer 48 kHz

**Decided.** "Open at 48,000 Hz where the device offers it; a device that offers only 44.1 kHz stays as today"
(HANDOFF §6 a10). The sample-exact tests rerun at 48 kHz, then b1 again.

**Today.**

How a stream's configuration is chosen. Every cpal stream the core opens goes through one of two functions in
`crates/decibell-core/src/media/audio_device.rs`:

- `input_config` (`:392-417`): `device.default_input_config()`, its channels, rate and sample format as they are;
  a 0-channel or 0-Hz answer, or an error, falls back to mono 48 kHz f32 (`default_stream_config`, `:445-451`).
- `output_config` (`:421-443`): the same with `default_output_config()`, falling back to stereo 48 kHz f32.

On Linux the device is either the ALSA `pulse` PCM with the node's name, `pulse:DEVICE='<node>'`, for a chosen
device (`pulse_routed_device`, `:163-195`), or cpal's ALSA default device for "Default" (`get_default_device`,
`:82-126`). cpal 0.15.3 is vendored (`crates/vendor/cpal`, patched in by `crates/decibell-core/Cargo.toml:243-244`).
Its ALSA `default_config` (`crates/vendor/cpal/src/host/alsa/mod.rs:463-499`) sorts the supported configs, takes
the best, and sets 44,100 Hz whenever the range holds it (`:491-494`); a plugin that accepts any rate reports one
continuous range (`:385-386`), so 44.1 kHz is chosen every time. The repository already records this:
`crates/decibell-core/src/media/output_rate_tests.rs:1-16` ("which the plugin's always does … PipeWire's nodes run
at 48 kHz, so every voice is resampled twice on the way out … and the microphone twice on the way in").

Who uses them (all Linux streams through cpal):

| Stream | Opened at | Through |
|---|---|---|
| Voice capture (a channel, a DM call) | `pipeline.rs:571-586`, input hot-swap `:881-899`, Studio Mode reopen `:1106-1124` | `build_input_stream_with_mode` `audio_device.rs:607-643` → `input_config` |
| Voice output (with stream audio mixed in, or voice only) | `pipeline.rs:536-565`, `:922`, `:970`, `:981` | `build_output_stream` `audio_device.rs:1177-1206` → `output_config` |
| Separate stream output | `pipeline.rs:975`, `:1012` | `build_stream_output_stream` `audio_device.rs:1210-1236` → `output_config` |
| Interface sounds outside voice (in voice they play in the voice output's mix, `pipeline.rs:566-567`, `cue.rs`'s `register_live`) | `crates/decibell-core/src/media/cue.rs:553-559` | `build_cue_output_stream` `audio_device.rs:1311-1337` → `output_config` |
| Microphone test capture | `crates/decibell-core/src/media/mic_test.rs:155-172` | `build_input_stream` `audio_device.rs:584-591` → `input_config` |
| Microphone test "Hear myself" | `mic_test.rs:191` | `build_loopback_output_stream` `audio_device.rs:1280-1307` → `output_config` |
| Attachment playback (client, not the core) | `gpui-client/crates/decibell-media/src/output.rs:69-80` (`Device::config`, `default_output_config()`), used by `rate()` and `open()` `:182-201` | its own cpal code; `decibell-media` does not depend on the core (`output.rs:82-83`) |

Not through cpal, and already right:

- The echo reference (`crates/decibell-core/src/media/aec_loopback.rs`): a native PipeWire capture of the sink's
  monitor. Its format request has no rate (`:783-806`, only the sample format), its latency hint is
  `480/48000` (`:648`), and it takes whatever rate is negotiated (`:726-735`): the graph's. Its in-app fallback
  is the voice output's own mix at that output's rate (`pipeline.rs:501-508`). Not touched.
- Go Live's application audio (`capture_audio_pipewire.rs:871-873`) asks PipeWire for 48000. Not touched.

Resampling between the device rate and Opus's 48 kHz (every one of these is skipped when the device runs at
48 kHz, so 48 kHz needs no other code change):

- capture: `CaptureChain::set_input_rate` (`capture_chain.rs:449-457`), `StereoCaptureChain::set_input_rate`
  (`capture_chain.rs:1385`);
- each peer's voice ring: `PeerAudio::new` / `set_output_rate` (`peer.rs:169-173`, `:374-401`), stereo at
  `:353-357` and `:472-476`;
- stream audio: `StreamOut` (`pipeline.rs:2557-2566`);
- the echo canceller's render reference: `capture_chain.rs:210-221`;
- the microphone test's loopback: `mic_test.rs:192`;
- interface sounds: `Sound::at_rate` (`cue.rs:115-127`, resampler `:132-156`); the client prepares each sound at
  48 kHz before its first play (`gpui-client/crates/decibell-app/src/audio.rs:49-51`, `:205`, `:228`), so on
  Linux that preparation is wasted today (the stream runs at 44.1 kHz). Of the sound files
  (`gpui-client/assets/sounds/`), `call_ring.wav` and `call_end.wav` are 44,100 Hz, all others 48,000 Hz;
- attachments: FFmpeg's resampler to the device rate (`gpui-client/crates/decibell-media/src/audio.rs:1`,
  `:237`).

Windows (WASAPI) today: cpal's WASAPI `default_format` returns the endpoint's shared-mode mix format
(`crates/vendor/cpal/src/host/wasapi/device.rs:488-514`, `GetMixFormat`), the device's own rate (Sound settings'
"Default Format"), usually 48 kHz. Streams open at the device's rate; there is no double resampling to fix. The
44.1 kHz code paths above still serve a Windows device whose mix format is 44.1 kHz.

**Change.**

1. On Linux, every stream listed in the table opens at 48,000 Hz when one of the device's supported ranges with
   the same channel count and sample format as cpal's default holds 48,000 Hz; otherwise it opens exactly as today
   (cpal's default, whatever rate that is). Channels and sample format are never changed, only the rate.
2. On Windows (and any non-Linux build) nothing changes.
3. The log line that names a device's configuration says both: what cpal proposed and what was opened (for
   example `Output device: 2ch @ 48000Hz (default 44100Hz)`), so a log shows which path was taken.
4. A 48 kHz device therefore has no resampler anywhere in the engine's path; the engine's code at a 44.1 kHz rate
   stays, used on Windows and by the tests.
5. Through ALSA's `pulse` plugin the "offer" is the plugin's range, which holds 48 kHz for every device, so in
   practice every Linux stream opens at 48 kHz, including a USB headset whose hardware runs only at 44.1 kHz:
   PipeWire's graph runs at 48 kHz by default, so that headset is then resampled once, by PipeWire's adapter,
   where today it went through the engine's resampler and PipeWire's (see Open points: this is the one place the
   owner's words "stays as today" can't be followed literally without asking PipeWire for the node's rate).

**Where and how.**

1. `crates/decibell-core/src/media/audio_device.rs`: add, beside `default_stream_config` (`:445`), a pure helper
   that the tests can call without a device:

   ```rust
   /// On Linux the voice rate is asked for first (owner, 2026-12-05, a10): cpal's ALSA host proposes
   /// 44,100 Hz whenever a device's range holds it, and the pulse plugin's always does, so a 48 kHz
   /// PipeWire graph resampled every stream twice. The default's channels and format are kept.
   #[cfg(target_os = "linux")]
   fn at_voice_rate(
       default: cpal::SupportedStreamConfig,
       ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
   ) -> cpal::SupportedStreamConfig {
       if default.sample_rate().0 == SAMPLE_RATE {
           return default;
       }
       ranges
           .into_iter()
           .filter(|r| r.channels() == default.channels() && r.sample_format() == default.sample_format())
           .find_map(|r| r.try_with_sample_rate(cpal::SampleRate(SAMPLE_RATE)))
           .unwrap_or(default)
   }
   ```

   `try_with_sample_rate` and `SupportedStreamConfigRange::new` exist in the vendored cpal
   (`crates/vendor/cpal/src/lib.rs:595-610`, `:648-660`).
2. `input_config` (`audio_device.rs:393`): in the `Ok(cfg)` arm, before reading the rate, on Linux only:
   `let cfg = match device.supported_input_configs() { Ok(r) => at_voice_rate(cfg, r), Err(_) => cfg };`.
   Keep the 0-channel / 0-Hz guard after it. Log both rates (Change 3). `output_config` (`:422`): the same with
   `supported_output_configs()`. Everything downstream already reads the rate back from what was opened
   (`OutputHandle.rate`, the `(stream, rate)` pairs), so no caller changes. Both functions are called inside the
   `DEVICE_OPEN` lock (`audio_device.rs:128-137`) by every builder: keep it that way.
3. `preferred_buffer_frames` (`:460-462`) is `rate / 25`: 1,920 frames at 48 kHz, the same 40 ms. Nothing to do.
4. `gpui-client/crates/decibell-media/src/output.rs:69-80`, `Device::config`: apply the same rule to
   `default_output_config()` (Linux only) with a local copy of the helper (the crate doesn't depend on the core,
   as `pulse_pcm_name` is already copied, `output.rs:82-96`). `rate()` and `open()` both call `config()`, so they
   stay in agreement; `open()` refuses a rate that differs from the one `rate()` gave (`:194-201`), which is why
   the choice must live in `config()` and nowhere else.
5. Interface sounds need no code: the client already prepares them at 48 kHz. After the change `call_ring.wav` and
   `call_end.wav` (44.1 kHz files) are resampled once at load (`cue.rs:115-127`) instead of played as they are.
   `call_ring.wav` ends in digital silence (its last 100 samples are 0), so resampling the file in one piece with
   silence around it (`cue.rs:147`) gives the same start as the loop join does; listen to the loop point anyway
   (b7 names it).
6. Update the module doc of `output_rate_tests.rs:1-16` (it describes today's 44.1 kHz streams in the present
   tense): the measurement stands, the streams moved to 48 kHz with a10.

**Tests.**

Sample-exact tests that already run at both rates (they must still pass; they keep guarding the 44.1 kHz path
that Windows and a Linux device without 48 kHz still use):

- `layout_rate_tests.rs` (`RATES = [48_000, 44_100]`, `:49-51`): `a_spatial_switch_ends_as_if_the_path_had_started_in_its_new_layout`,
  `switching_spatial_audio_is_clean_at_every_rate`, `switching_studio_mode_is_clean_however_the_talkspurt_ends`,
  `a_studio_switch_ends_as_if_the_talker_had_started_in_studio_mode`, `the_last_frame_of_a_format_is_faded_not_concealed`,
  `spatial_audio_switched_on_again_starts_at_the_new_place`, `a_device_back_after_a_switch_plays_nothing_of_the_old_layout`,
  `a_layout_change_waits_only_when_there_is_something_to_fade`.
- `stream_layout_tests.rs:153`, `switching_stereo_stream_audio_never_swaps_or_splits_a_pair`.
- `stream_mix_tests.rs:419-423`, `one_stream_plays_exactly_what_the_per_peer_drain_played`, and `:450-454`,
  `a_stream_plays_at_the_volume_the_engine_was_handed`.
- `pipeline.rs:3679-3693`, `three_talking_peers_allocate_nothing_in_steady_state`; `:3699-3710`,
  `new_receive_path_gives_the_old_pcm`.
- `capture_chain.rs:1661`, `the_capture_path_allocates_nothing_per_frame`; `:1786-1801`,
  `capture_path_plain_output_remains_bit_exact` (pinned hashes at 48 and 44.1 kHz).
- `mic_test.rs:418-421`, `the_meter_reads_what_the_capture_path_delivers`.
- `cue.rs:793`, `resampling_keeps_time_and_pitch` (a 44.1 kHz sound at other rates: now the ring's real case).
- `aec_tests.rs:243`, `the_reference_follows_the_loopbacks_state` (render at 44.1, loopback at 48).
- `output_rate_tests.rs:66`, `what_the_44_1_khz_round_trip_costs` (a measurement).

Sample-exact tests at 48 kHz only, which after the change model the shipped Linux path exactly: the `Listener` of
`voice_test_support.rs` (`OutputCtl::new(48_000)`, `:201-207`; used by `studio_path_tests`, `spatial_path_tests`,
`epoch_path_tests`) and `click_tests.rs`'s `Device` (`:99`, `48_000`; used by `click_tests` and
`layout_click_tests`). Rerun all of them; no new sample-exact test is needed for the processing itself, because
nothing changes at a given rate.

New:

- Core unit, `audio_device.rs`'s test module (Linux): `the_voice_rate_is_asked_for_where_the_range_holds_it`,
  driving `at_voice_rate` with `SupportedStreamConfigRange::new`: a 44.1 kHz default and one range 1 … 384,000 Hz →
  48,000; a 44.1 kHz default and only `44100..=44100` → 44,100; a range holding 48 kHz but with another channel
  count or sample format only → the default unchanged; a 48 kHz default → unchanged; several ranges, the matching
  one second → 48,000.
- The same cases in `gpui-client/crates/decibell-media/src/output.rs`'s Linux test module for its copy.
- Extend the ignored device test `pulse_pcm_routes_playback_and_capture_without_env` (`audio_device.rs:1621-1776`,
  run by hand: it needs a sound server and `pactl`): assert that `pb_cfg.sample_rate.0` and `cap_cfg.sample_rate.0`
  are 48,000 on the null sink, and that `pactl list sink-inputs` / `source-outputs` show the stream's sample spec at
  `48000Hz`.
- Self-test (optional but cheap): `voice-devices` already works on two null sinks of its own
  (`gpui-client/crates/decibell-voice/src/selftests.rs:75`); have it read each of our streams' sample spec on those
  sinks with `pactl` as the device test does, and fail on anything but 48000 Hz. Rerun `voice-devices`,
  `voice-cues`, `media-output-device`, `settings-audio-meter`, `voice-studio`, `voice-spatial`.

Listening (after it lands): **b1** again, all steps, with step 9 (a USB headset that offers only 44.1 kHz) now
meaning "a 44.1 kHz-only headset, resampled once by PipeWire"; **b7** (interface sounds, with the ring's loop
point: the ring is now resampled); **b10** step 7 (attachments, devices at different rates); **b11** (the microphone
test); **b12** (a chosen device). b6's "(best with A's output at 44.1 kHz)" no longer reaches the engine's 44.1 kHz
path on Linux; that path is now heard only on Windows with a 44.1 kHz mix format (§6 (e)).

**Documents.**

- `docs/FEATURES.md` row "Devices" (7.6, line 131): add "On Linux every stream (voice in and out, the separate
  stream output, interface sounds, the microphone test, attachments) opens at 48 kHz, PipeWire's own rate, so
  nothing is resampled between the engine and the sound server; Windows opens the device's own mix format."
- `gpui-client/PARITY.md` row 7.6 (line 141): drop the "**Missing** … a10 …" clause, add the new unit tests and
  the self-test check; keep the owner's items.
- `gpui-client/HANDOFF.md` §6 a10 (line 1767): built (commit); b1 step 9 (line 1876) and b6 (line 1912) as above.
- `crates/decibell-core/src/media/output_rate_tests.rs:1-16`: the module doc (step 6).

**Traps.**

- Audio rule: never change when samples are produced or consumed. This changes only the rate a stream is opened
  at; don't touch callback sizes, ring sizes or pacing. `low_water_samples`, `prime_frames` and
  `estimate_aec_delay_ms` (`pipeline.rs`) already take the rate.
- Keep the default's channel count and sample format. A different channel count changes the capture callback's
  downmix (`audio_device.rs:490-549`) and the output's channel spread.
- Linux only (`#[cfg(target_os = "linux")]`). On Windows cpal's WASAPI ranges are the common rates that
  `IsFormatSupported` accepts in shared mode; leave that path exactly as it is, and keep
  `gpui-client/tools/win-check.sh` green (the helper must not be referenced from non-Linux code).
- `decibell-media`'s `rate()` and `open()` must make the same choice, or `open()` refuses the stream
  (`output.rs:194-201`).
- Don't delete the 44.1 kHz test cases: they still guard Windows.
- `supported_*_configs()` opens the PCM to ask, as `default_*_config()` already does internally
  (`alsa/mod.rs:463-482`): call it only where a stream is opened, never on a per-frame path.

**Open points.**

- "A device that offers only 44.1 kHz stays as today": through ALSA's `pulse` plugin the engine can't see the
  hardware's rate; the plugin offers 48 kHz for every device. Recommendation: let the plugin's range decide (in
  practice 48 kHz everywhere on PipeWire). With PipeWire's graph at 48 kHz a 44.1 kHz-only headset is then
  resampled once, by PipeWire, instead of by the engine and PipeWire; b1 step 9 is where the owner hears it. The
  alternative, if he wants it literally: ask the sound server for the node's rate (`pactl list sinks` /
  `sources`, the "Sample Specification" line, or PipeWire's `audio.rate`) and open at that rate; that adds a
  process spawn or a PipeWire query to every device open.
- Attachment playback is not an "engine" stream but has the same double resampling. Recommendation: include it
  (step 4), since the owner's words are "Linux audio streams".
- Windows: recommendation, untouched (it already opens the device's own rate).

**Size.** Small: one helper used in two places in the core and copied once in `decibell-media`; the work is
running the suites, the device checks and the listening tests.

---

## a6. A setting for Studio Mode (stereo) senders in spatial audio

**Decided.** The owner's words: "This should be a toggled setting for the user. "Ignore spatial position for
studio mode". When it's on (this should be the default), the user should hear studio mode senders just like they
would if they had spatial audio off, and the users with studio mode on should disappear from the spatial audio UI.
When it's off, studio mode peers should fold to mono and then get placed." (HANDOFF §6 a6; audit 2's C-33.)

**Today.**

- How the receiver knows a sender is in Studio Mode: every packet's flags byte carries `FLAG_STEREO` (`0x08`,
  `crates/decibell-core/src/media/pipeline.rs:199-200`), set by the sender's Studio branch (`:1257-1260`,
  `:1297`, keepalives included). `on_voice_datagram` reads it (`:1979-1981`) and calls
  `PeerAudio::set_wire_stereo` (`peer.rs:329-338`, the newest arrival; makes the stereo decoder). The flags byte
  stays with the payload in the jitter buffer, and the drain decodes each packet with its own format, in play order:
  `packet_stereo` (`pipeline.rs:2445-2449`), `format_ends` (`:2451-2455`), `peer.decoder_stereo()`.
- Where spatial processing is applied, per peer, in `drain_peer_voice` (`pipeline.rs:2035-2437`):
  - `layout_step` decides whether the peer is played as wanted (`pipeline.rs:2040-2045`; `peer.rs:263-283`). Its
    inputs: the next packet's format, the listener's `spatial_enabled` (one value for every peer), whether a device
    pulls the ring. A change mid-talkspurt fades the next frame out (`FadeOutNext`), waits for the ring to play out
    (`Wait`), then `apply_layout` (`peer.rs:285-324`): the spatializer is reset when leaving spatial
    (`:287-289`), the ring is re-laid and emptied under its lock (`set_output_stereo`, `:349-370`), the resampler
    restarts, and the next frame fades in over 20 ms (`onset_pending`). This is how Spatial Audio switched mid-speech
    and Studio Mode switched by a talker are click-free (audit 2, C-21, C-28, C-45).
  - The peer's place: `spatial_target`, its pushed position or `[0.0, 0.52]` (`pipeline.rs:2051-2054`).
  - Stereo (Studio) peer: `if spatial { peer.spatial.process_stereo_in_place(&mut f32_frame, spatial_target); }`
    (`pipeline.rs:2231-2233`), after gain, the onset fade and the format fade. `process_stereo_in_place`
    (`spatial.rs:182-189`) runs `step_sample(L, R)` (`spatial.rs:115-170`): each ear is computed from its own input
    channel, so at a hard pan the far ear gets the other channel delayed and filtered, and most of that channel is
    lost (C-33's question).
  - Mono peer: `process_mono_to_stereo` (`pipeline.rs:2417-2423`; `spatial.rs:172-180`, `step_sample(s, s)`).
- The setting's neighbours: `AppSettings.spatial_audio_enabled` and `spatial_positions_by_uid`
  (`crates/decibell-core/src/config.rs:72-78`); defaults come from serde (`config.rs:249-253`), pinned by
  `default_settings_are_the_serde_defaults` (`:798-816`). The engine gets Spatial Audio as
  `ControlMessage::SetSpatialAudioEnabled` (`pipeline.rs:65-67`, handled `:1143-1150`; positions `:1151-1154`),
  through `VoiceEngine::set_spatial_audio_enabled` (`media/mod.rs:633-635`) and
  `api::voice::set_spatial_audio_enabled` (`crates/decibell-core/src/api/voice.rs:606-621`).
- The client: `actions::voice::set_spatial_audio_enabled` (`gpui-client/crates/decibell-model/src/actions/voice.rs:767-777`)
  saves, tells the engine and pushes every position (`push_spatial_positions`, `:737-764`: the others in the
  session, sorted, each at its saved place or on the default arc, `spatial_position_of`, `:715-725`). A new engine
  is handed the saved audio preferences by `engine_prefs` / `send_pref` / `apply_voice_prefs` (`:387-500`).
- Settings → Audio → Voice Processing: "Music / Studio Mode", then "Spatial Audio" ("Position people in 2D space
  around you for binaural headphone audio — arrange seats from the Spatial Audio button while in voice"), then the
  dimmed processing group (`gpui-client/crates/decibell-settings/src/tabs/audio.rs:1036-1079`; the Spatial Audio row
  `:1051-1060`; the tab's copy of the settings, `Shown`, `:50-72`, filled by `shown`, `:98-126`).
- The stage: `gpui-client/crates/decibell-voice/src/spatial.rs`. `SpatialStage::connected_peers` (`:217-260`) lists
  the nodes: the call peer, or every participant but us; sorted; each drawn at the dragged place or
  `spatial_position_of(settings, uid, &uids)` over that same list. `render` (`:278-300`) drops a press, a hover and
  a focus handle whose person is no longer listed; a drag in progress of someone who left is cancelled
  (`cancel_spatial_drag`: the engine gets the saved place back). Closing the stage mid-drag saves the place
  (`:155-163`). The footer (`:619-628`) says "Others in this voice channel will appear here" when nobody is listed.
  Reset (`:657-674`) resets the listed people. The stage watches the voice session, the participants and the
  settings (`:126-132`).
- The client knows only its own Studio Mode (`VoiceSession.studio_active`, `gpui-client/crates/decibell-model/src/live/voice/session.rs:85-87`,
  from the `voice_studio_mode` event). Nothing tells it which other people send in Studio Mode.

**Change.**

1. A setting "Ignore spatial position for Studio Mode", on by default, saved in the profile. A profile without it
   reads as on.
2. Spatial Audio off: nothing changes, whatever the setting.
3. Spatial Audio on, the setting on: a sender whose packets are flagged `FLAG_STEREO` is played exactly as with
   Spatial Audio off (sample-exact: the same samples a listener with Spatial Audio off gets). Mono senders are
   placed as today. The person has no node on the stage (no node, tether, name, tab stop; not counted for Reset;
   not in the footer readout). When they leave Studio Mode, their node comes back at its saved or default place.
4. Spatial Audio on, the setting off: a stereo sender's decoded frame (after its volume, the onset fade and any
   format fade) is folded to mono, `m = (L + R) * 0.5` per sample, and then placed exactly as a mono sender at the
   same place (sample-exact against the spatializer's reference fed `(m, m)`). The person is on the stage like
   everyone else.
5. Switching the setting while a Studio sender talks: that sender fades out across one frame, a short gap while the
   ring plays out, then fades in over 20 ms in the new way; never a step (the same as Spatial Audio switched, C-28).
   Mono senders are untouched (no fade, sample-identical to a run without the switch). Switched in a pause, the
   change is made at once.
6. A sender switching Studio Mode while the listener has Spatial Audio on and the setting on: one fade-out, gap,
   fade-in (format and placement change at the same packet), as a Studio switch is today.
7. The engine reports each remote person's Studio Mode to the client when it changes: `voice_user_studio_mode
   {uid, active}`, active when their packets start carrying `FLAG_STEREO`, inactive when they stop or when the peer
   is dropped for silence (5 s). Derived from the media plane: no wire or server change.
8. Nobody else moves on the stage or in the ears when someone enters or leaves Studio Mode (recommendation; see
   Open points): the default arc stays computed over everyone in the session.
9. A node being dragged whose person switches Studio Mode on (setting on) disappears; the drag ends as a release:
   a moved node's place is saved, a mere press saves nothing (recommendation; see Open points).

**Where and how.**

Core:

1. `crates/decibell-core/src/config.rs:72-78`: after `spatial_positions_by_uid` add
   ```rust
   /// "Ignore spatial position for Studio Mode" (owner, 2026-12-05, a6): a Studio Mode (stereo) sender is
   /// heard as with Spatial Audio off and left off the stage; off: folded to mono, then placed. Default on.
   #[serde(default = "default_true")]
   pub spatial_ignore_studio_mode: bool,
   ```
   and `assert!(d.spatial_ignore_studio_mode);` in `default_settings_are_the_serde_defaults` (`:798-816`).
2. `crates/decibell-core/src/media/spatial.rs:182-189`: replace `process_stereo_in_place` with
   ```rust
   /// A Studio Mode (stereo) frame folded to mono, then placed like a mono voice (a6).
   pub fn process_stereo_folded_in_place(&mut self, stereo: &mut [f32], target: [f32; 2]) {
       for pair in stereo.chunks_exact_mut(2) {
           let m = (pair[0] + pair[1]) * 0.5;
           let (l, r) = self.step_sample(m, m, target);
           pair[0] = l;
           pair[1] = r;
       }
   }
   ```
   Nothing else calls `process_stereo_in_place` (only `pipeline.rs:2232` and the test at
   `spatial_path_tests.rs:150`). No allocation.
3. `pipeline.rs`: a control message and the engine's state.
   - `ControlMessage` (`:65-67`): add `SetSpatialIgnoreStudioMode(bool)`.
   - State (`:625-626`): `let mut spatial_ignore_studio = true;` (the default, so packets that arrive before the
     client's preference follow it).
   - Handler beside `:1143-1150`: set it (log once on change, as Spatial Audio does). Nothing else: each peer's
     ring changes in its next drain through `layout_step`.
4. `pipeline.rs:2014-2031`, `VoiceDrain`: add `pub spatial_ignore_studio: bool` beside `spatial_enabled`. Set it
   at `:1605-1617` from the state. The six test literals (`click_tests.rs:273`, `:338`; `layout_rate_tests.rs:178`;
   `layout_click_tests.rs:67`; `voice_test_support.rs:255`; `pipeline.rs:3650`) get a field of their own
   harness (`false` by default, so every existing test keeps testing a placed Studio sender, now folded; see
   Traps).
5. `drain_peer_voice` (`pipeline.rs:2040-2041`): compute the spatial wanted for this peer from the format of the
   next packet to play, the same value `layout_step` uses:
   ```rust
   let next_stereo = peer.voice_jitter.peek_next().map(|d| packet_stereo(d));
   let next_format_stereo = next_stereo.unwrap_or(peer.decoder_stereo());
   let spatial_wanted = cx.spatial_enabled && !(cx.spatial_ignore_studio && next_format_stereo);
   let layout = peer.layout_step(next_stereo, spatial_wanted, cx.ring_paced, cx.now);
   ```
   `layout_step` and `apply_layout` stay as they are: a change of `spatial_wanted` (the setting switched, a sender's
   format changing) goes through the same fade-out / wait / fade-in as Spatial Audio switched. For a Studio sender
   the ring is stereo both ways, and `apply_layout` resets the spatializer when leaving spatial (`peer.rs:287-289`),
   so placing again starts at the current place (as `spatial_audio_switched_on_again_starts_at_the_new_place`
   requires).
6. `pipeline.rs:2231-2233`, the stereo branch: `if spatial { peer.spatial.process_stereo_folded_in_place(&mut f32_frame, spatial_target); }`.
   `spatial` is `peer.ring_spatial()` (`:2050`): with the setting on it is false for a Studio sender (played as
   sent); with it off it is true (folded and placed). The mono branch (`:2417-2423`) is unchanged.
7. The report to the client.
   - `peer.rs:329-338`: `set_wire_stereo` returns `true` when the value changed.
   - `VoiceEvent` (`pipeline.rs:81-99`): add `PeerStudioMode(String, bool)` (the peer's media id, active).
   - `on_voice_datagram` (`pipeline.rs:1979-1981`): `if peer.set_wire_stereo(peer_stereo) { let _ = rx.event_tx.send(VoiceEvent::PeerStudioMode(peer.name.clone(), peer_stereo)); }`
     (a `String` clone only on a change, never per packet).
   - The stale-peer sweep (`pipeline.rs:1657-1678`): before dropping a peer whose `is_wire_stereo()` is true, send
     `PeerStudioMode(name, false)`. Extract the sweep into a function (for example
     `fn remove_stale_peers(peers: &mut HashMap<PeerKey, PeerAudio>, now: Instant, event_tx: &Sender<VoiceEvent>) -> bool`)
     so it can be unit-tested; it keeps sending the speaking-stopped events it sends today.
   - The event bridge (`crates/decibell-core/src/media/mod.rs:472-516`): an arm like `UserStateChanged`'s
     (`:483-487`): `media_uid(&key)` (`:198-203`) then `events::emit_voice_user_studio_mode(uid, active)`.
8. `crates/decibell-core/src/events.rs`: a payload beside `VoiceStudioModePayload` (`:1549-1552`):
   `#[serde(rename_all = "camelCase")] pub struct VoiceUserStudioModePayload { pub uid: i64, pub active: bool }`,
   a name constant beside `VOICE_STUDIO_MODE` (`:299`), `pub const VOICE_USER_STUDIO_MODE: &str = "voice_user_studio_mode";`,
   and `emit_voice_user_studio_mode` beside `emit_voice_studio_mode` (`:1620-1622`). In
   `crates/decibell-core/src/events/core_event.rs:212-216` add the variant
   `VoiceUserStudioMode(VoiceUserStudioModePayload) => VOICE_USER_STUDIO_MODE;` with a doc line. In
   `events/golden_tests.rs` add a sample after `:623` (`emit_voice_user_studio_mode(1002, true);`), add the name to
   `NOT_LISTENED` (`:893-912`, "native client: who sends in Studio Mode, for the spatial stage"), then rewrite
   `crates/decibell-core/tests/golden/events.json` with `DECIBELL_BLESS_GOLDEN=1` (`golden_tests.rs:17-18`) and
   check the diff is that one entry.
9. `VoiceEngine::set_spatial_ignore_studio_mode(&self, ignore: bool)` beside `set_spatial_audio_enabled`
   (`media/mod.rs:633-635`); `api::voice::SetSpatialIgnoreStudioModeArgs { ignore: bool }` and
   `set_spatial_ignore_studio_mode` beside `api/voice.rs:606-621`, the same shape.

Client model (`gpui-client/crates/decibell-model/src/`):

10. `actions/voice.rs`: `EnginePref::SpatialIgnoreStudioMode(bool)` (`:389-402`); in `engine_prefs`
    (`:412-426`, the array becomes `[EnginePref; 12]`) append it **last**, so the indices the tests read
    (`voice_prefs_tests.rs:71`) don't move; a `send_pref` arm (`:428-451`). A new action beside
    `set_spatial_audio_enabled` (`:767-777`):
    ```rust
    /// "Ignore spatial position for Studio Mode" (saved; the running engine changes each Studio sender's
    /// layout at its next drain, faded).
    pub fn set_spatial_ignore_studio_mode(ignore: bool, cx: &mut App) {
        let Some(model) = model(cx) else { return };
        change(&model, |s| s.spatial_ignore_studio_mode = ignore, cx);
        fire("set_spatial_ignore_studio_mode",
            api::voice::set_spatial_ignore_studio_mode(api::voice::SetSpatialIgnoreStudioModeArgs { ignore }), cx);
    }
    ```
    No position push is needed: `push_spatial_positions` keeps pushing everyone's place (Studio senders included),
    so the engine already has a Studio sender's place when the setting is switched off.
11. `live/voice/session.rs`: in `VoiceSession` (`:74-101`) add `pub(crate) studio_peers: HashSet<Uid>` (who the
    running engine reports as sending in Studio Mode), `pub fn is_studio_peer(&self, uid: Uid) -> bool`, and
    `pub(crate) fn set_studio_peer(&mut self, uid: Uid, active: bool, cx: &mut Context<Self>)` that notifies only
    when the set changes (as `set_studio_active`, `:220-225`). Clear it in `enter` when the channel changed
    (`:243-254`), in `enter_call` (`:256-267`) and `disconnect` (`:269-281`); `reset` (`:283-287`) rebuilds the
    struct already. Clearing on `enter` matters: a channel switch stops the old engine in the background
    (`crates/decibell-core/src/api/voice.rs:203`) and starts a new one (`:243`), which reports each Studio sender
    again at its first packet; a late event of the old engine must not linger.
12. `events/voice.rs` (beside `voice_studio_mode`, `:88-91`): `voice_user_studio_mode(model, p, cx)` →
    `if p.uid > 0 { session.update(|s, cx| s.set_studio_peer(p.uid, p.active, cx)) }`. Route it in `events/mod.rs`
    (beside `:165`), list it among the events that name nobody in `events/users.rs` (beside `:127`; the match has
    no wildcard), and change the count in `events/tests.rs:1029` to 91 with its comment.

Client UI:

13. `gpui-client/crates/decibell-settings/src/tabs/audio.rs`: add `spatial_ignore_studio: bool` to `Shown`
    (`:50-72`) and `shown` (`:98-126`); after the Spatial Audio row (`:1051-1060`) add, while Spatial Audio is on
    (`.when(spatial, …)`, the idiom of the stream output device and the ducking amount, `:1099`, `:1130`):
    ```rust
    ToggleRow::new(
        "audio-spatial-ignore-studio",
        "Ignore spatial position for Studio Mode",
        "Hear people using Music / Studio Mode in stereo as they send it, and leave them off the Spatial Audio stage. Off: their sound is folded to mono and placed like everyone else's",
        ignore,
    )
    .probe("audio-spatial-ignore-studio")
    .on_toggle(move |_, _, cx| actions::voice::set_spatial_ignore_studio_mode(!ignore, cx))
    ```
14. `gpui-client/crates/decibell-voice/src/spatial.rs`, `connected_peers` (`:217-260`): compute `uids` over
    everyone as today (`:248`, so a drawn place is still the heard place, the same list as
    `push_spatial_positions`), then leave out the hidden people when building the nodes:
    `hidden = settings.spatial_ignore_studio_mode && session.is_studio_peer(uid)`. Everything that reads
    `connected_peers` (the arrows' `key_step`, `:211`, the tethers, Reset's `peer_uids`, `:307`) then skips them.
    The stage already redraws on a session change (it watches `voice.session`, `:129`).
15. `render` (`:282-289`): when the pressed node is gone, tell the two cases apart. Hidden by Studio Mode (still a
    participant, or the call peer): end the press as a release, `if let Some([x, y]) = p.release() {
    actions::voice::set_user_spatial_position(p.uid, x, y, cx) }`, like closing the stage mid-drag (`:155-163`).
    Gone from the session: `cancel_spatial_drag` as today.
16. Footer (`:619-628`): when nobody is drawn but someone is hidden, say so instead of "Others in this voice
    channel will appear here": recommended text "People in Studio Mode are heard as they send, not placed". Keep
    the text going through `probes::text("spatial-footer", …)` (`:628`) so a self-test can read it.

**Tests.**

Existing, to keep and adapt (core, `crates/decibell-core/src/media/`):

- `spatial_path_tests.rs:129-157`, `spatializer_matches_the_reference_sample_for_sample`: its stereo half
  (`:145-155`) tests the removed `process_stereo_in_place`; make it test `process_stereo_folded_in_place` against
  `rf.step(m, m, at)` with `let m = (l[i] + r[i]) * 0.5;` (0 ULP).
- `spatial_path_tests.rs:261-321`, `receive_path_with_spatial_audio_is_sample_exact`: its Studio peer's reference
  is `rf.step(s[0], s[1], …)` (`:303`). Run `spatial_run` twice, with the setting off and on: off, the Studio
  peer's reference becomes `let m = (s[0] + s[1]) * 0.5; rf.step(m, m, targets[j])`; on, the Studio peer's played
  run equals the unplaced stereo reference (as `studio_path_tests.rs:228-243` builds it, `ring_ref(&studio, true,
  0.9)`; move it to `voice_test_support.rs` to share it), and the mono peer is placed exactly as now. Add a
  `spatial_ignore_studio` field to `voice_test_support::Listener` (`:178`, used at `:263`).
- `layout_rate_tests.rs` and `layout_click_tests.rs`: give `RateRx` (`layout_rate_tests.rs:81-102`) and the click
  tests' `Rx` an `ignore_studio` field, default `false`, passed to `VoiceDrain`, so
  `switching_spatial_audio_is_clean_at_every_rate`, `spatial_audio_switched_on_again_starts_at_the_new_place` and
  `a_device_back_after_a_switch_plays_nothing_of_the_old_layout` keep testing a placed Studio talker.
  `a_device_back_after_a_switch_plays_nothing_of_the_old_layout` loops `while !rx.peer().ring_spatial()`
  (`:647`): with the setting on it would never end.
- `layout_rate_tests.rs`'s Studio switch tests (`switching_studio_mode_is_clean_however_the_talkspurt_ends`,
  `a_studio_switch_ends_as_if_the_talker_had_started_in_studio_mode`) run with Spatial Audio off: unchanged.

New, core (sample-exact and click; every one at 48 and 44.1 kHz where `RateRx` is used):

- `spatial_path_tests.rs`: the two runs above are the sample-exact tests of Change 3 and 4 (plain and sealed).
- `layout_rate_tests.rs`, `switching_the_studio_setting_is_clean_at_every_rate`: a Studio talker, Spatial Audio on,
  the setting switched on → off and off → on at steps 90 … 94, talking and in a pause: `assert_clean` as
  `switching_spatial_audio_is_clean_at_every_rate` does (`:333-362`), and the talker heard after the switch.
- `layout_rate_tests.rs`, `the_studio_setting_switch_ends_as_if_the_path_had_started_that_way`: as
  `a_spatial_switch_ends_as_if_the_path_had_started_in_its_new_layout` (`:280-308`): from 400 ms after the last
  switch, `exact_lag` against a listener that had the final setting from the start (both ears).
- `layout_rate_tests.rs`, `the_studio_setting_leaves_mono_talkers_alone`: a mono talker, Spatial Audio on, the
  setting switched several times while it talks: the output is sample-identical to a run without the switches.
- `layout_rate_tests.rs`, `a_studio_switch_with_spatial_audio_on_is_one_fade`: the talker switches Studio Mode on
  and off while the listener has Spatial Audio on and the setting on (with `Closing` as in
  `switching_studio_mode_is_clean_however_the_talkspurt_ends`): no step beyond the steady signal's, and from the new
  talkspurt on the samples of a fresh listener (as `a_studio_switch_ends_as_if_the_talker_had_started_in_studio_mode`).
- `pipeline.rs` unit: `a_peers_studio_mode_is_reported_once_per_change`: datagrams mono ×10, stereo ×10 (one
  reordered mono among them is allowed to flip it: assert what the code does and say so), mono ×10 through
  `on_voice_datagram`; the events read from the channel are exactly `PeerStudioMode(true)` then `(false)`; and
  `remove_stale_peers` on a stale Studio peer sends `PeerStudioMode(false)`.
- `config.rs`: the default (step 1); a config without the field reads as on.
- `events/golden_tests.rs`: `every_event_matches_the_golden_wire_shape`, `every_variant_has_a_golden_sample`,
  `renderer_listeners_match_core_events` pass with the new event.

New, client:

- `decibell-model`: `actions/voice_prefs_tests.rs`: both tests (`:12-45`, `:49-72`) gain the last entry
  (`SpatialIgnoreStudioMode(false)` in the first with `spatial_ignore_studio_mode: false` set, `(true)` in the new
  profile's). In `live/spatial_tests.rs`: `a_studio_sender_is_reported_and_forgotten`: deliver
  `CoreEvent::VoiceUserStudioMode` for a participant, `is_studio_peer` is true; a channel switch (`enter` with a new
  key), a disconnect and a call each clear it.
- `decibell-voice`: if the hiding rule is a pure function (for example
  `fn drawn(uids: &[Uid], hide: impl Fn(Uid) -> bool)`), a unit test that hidden people are left out and that the
  places of the others are the same as with nobody hidden.
- `decibell-settings`: the row's probe is drawn only while Spatial Audio is on.
- Self-test `voice-spatial-studio` (in `gpui-client/crates/decibell-voice/src/selftests/spatial.rs`, beside
  `voice-spatial`, `:37`, `:42`): perf4 needs a headless step that switches Studio Mode on, for example
  `audio-studio` beside `audio-raw` (`gpui-client/crates/decibell-model/src/bin/headless/live.rs:38`, `:175`). perf4
  in Studio Mode sends 440 Hz left and 660 Hz right (as `voice-studio`'s microphone,
  `selftests/studio.rs:25-30`); we have Spatial Audio on and perf4's saved place hard right. Setting on (a new
  profile's): no `spatial-node:{perf4}` probe on the stage, the footer probe as recommended when perf4 is alone,
  our left ear has 440 Hz well above 660 Hz and the right ear the reverse (as sent), at the level played. Setting
  off in Settings → Audio: the node is drawn; both ears carry both tones (folded) and the right ear is louder than
  the left by at least 6 dB (placed right). On again: the node gone, the ears as sent. Then `voice-spatial`,
  `voice-studio` and the theme captures (`gpui-client/crates/decibell-app/tests/theme_screens.rs:56`) rerun.

Listening: **HANDOFF §6 b6**, with a new step: "B in Studio Mode playing music placed hard right on A's stage,
Spatial Audio on: with 'Ignore spatial position for Studio Mode' on (the default) A hears B's stereo as sent and B
is not on the stage; A switches the setting off and on a few times while B plays: each time a fade out, a short gap
and a fade in, B placed right (folded to mono) when off, as sent when on; C, mono, never changes." And the last
sentence of **b5** ("again with A's Spatial Audio on") now runs with the setting on (B heard as sent) and once with
it off (B folded and placed).

**Documents.**

- `docs/FEATURES.md` row "Spatial audio" (7.13, line 138): add the setting and its rule: "Settings → Audio's
  'Ignore spatial position for Studio Mode' (on by default, shown while Spatial Audio is on): a person sending in
  Music / Studio Mode is heard in stereo as sent, as with Spatial Audio off, and has no node on the stage (nobody
  else moves); off, their sound is folded to mono and placed like anyone's. Switched while they play, their voice
  fades out and back in." Row "Music / Studio Mode" (7.12, line 137): replace "(and positioned, if they use spatial
  audio)" with "(with Spatial Audio on, heard as sent unless the listener turned 'Ignore spatial position for Studio
  Mode' off: then folded to mono and placed, 7.13)". Row "Settings → Audio" (9.5, line 167): "Voice Processing:
  Music / Studio Mode (off), Spatial Audio (off) with 'Ignore spatial position for Studio Mode' (on) while it is on,
  …".
- `gpui-client/PARITY.md` row 7.13 (line 148): drop the "**Missing** … a6 …" clause; add `voice-spatial-studio`
  and the new core and model tests; keep "**Owner:** HANDOFF §6 b6". Row 9.5 (line 177): add the new switch and
  `voice-spatial-studio`. Row 7.12 (line 147): add the event and the tests that a Studio talker is reported.
- `gpui-client/HANDOFF.md` §6 a6 (line 1751): built (commit); b6 (line 1909) the new step; b5 (line 1903) its last
  sentence.
- `gpui-client/docs/audit2-c.md` row C-33 (line 236): answered by the owner (a6) and built.
- The events doc comment of the core (`events/core_event.rs`) gets the variant's line; nothing in `proto/`.

**Traps.**

- The audio rule: both the fold and the bypass change what is heard; the sample-exact tests above and b6 are
  required. A setting switch must never empty a ring mid-wave: feed the wanted layout into the one `layout_step`;
  don't add a second switching mechanism or call `apply_layout` directly.
- Decide the wanted spatial from the **next packet to play** (`peek_next`, falling back to `decoder_stereo`), not
  from `is_wire_stereo()` (the newest arrival). Otherwise, at a sender's switch, the buffered old-format frames are
  played the new way and the peer fades twice.
- The fold's arithmetic is the reference's: `(L + R) * 0.5` in f32, before `step_sample`, after gain and fades.
  Any other order or a `/ 2.0` written elsewhere breaks the 0 ULP tests.
- Existing tests that wait for a Studio talker's ring to become spatial (`layout_rate_tests.rs:647`) hang with the
  setting on: their harness default must be off.
- Resources: the event is sent only on a change (no `String` per packet); the fold allocates nothing; the stage
  draws only when the session or settings notify.
- No wire or server change: `FLAG_STEREO` is already on every Studio packet.
- Three places hold the default "on": the serde default, the engine's initial `spatial_ignore_studio = true`, and
  the model's settings (which come from `AppSettings::default`). The Settings row reads the saved value.
- A drawn place must stay the heard place: the stage's arc list and `push_spatial_positions` must stay the same list
  (everyone but us), hidden people included.
- After a channel switch the old engine may still emit for a moment (it stops in the background): clear the set on
  `enter`.

**Open points.**

- The default arc while someone is hidden. Recommendation: computed over everyone, hidden people included, so
  nobody else moves when someone switches Studio Mode or at a join (the engine learns who is in Studio Mode only
  from their first packet), at the cost of a gap on the arc where the hidden person would sit. Alternative: the
  arc over the drawn people only; the others then glide to new places at each Studio switch (in about 26 ms),
  and `push_spatial_positions` must be rerun on each report and setting switch.
- A dragged node whose person enters Studio Mode. Recommendation: saved where it was dropped, as when the stage
  closes mid-drag. Alternative: cancelled, as when the person leaves.
- The fold's level. Recommendation: `(L + R) * 0.5`: a Studio sender with a mono microphone (captured as two equal
  channels, `audio_device.rs:511-518`) keeps exactly its level; a hard-panned stereo source is 6 dB quieter.
  Alternative `(L + R) / √2` (3 dB louder for the common dual-mono case).
- The setting's place and words. Recommendation: Settings → Audio → Voice Processing, right under Spatial Audio,
  shown only while Spatial Audio is on; title "Ignore spatial position for Studio Mode" (the owner's words with
  the feature's capitals), description as in step 13. Alternatives: always shown; also a switch in the Spatial
  Audio popover.
- The footer when everyone is hidden. Recommendation: "People in Studio Mode are heard as they send, not placed".
- Reset while someone is hidden. Recommendation: resets only the drawn people (the tooltip says "everyone here").

**Size.** Medium: one decision per peer in the core's receive path plus a new event through the event table and
its golden files, a config field, the model, a Settings row and the stage; most of the work is the sample-exact
and click tests and the self-test.
