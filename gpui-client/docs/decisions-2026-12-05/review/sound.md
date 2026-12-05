# Review `sound`: a9 (DTX off), a10 (Linux 48 kHz), a6 (Ignore spatial position for Studio Mode)

Branch `gpui-client`, head `8b96259a`. Read-only review: nothing built or run. Line numbers are at HEAD unless a commit is named.

---

## a9. Opus DTX off in normal voice (`b68aef79`, follow-up `ea86a7a2`)

### (a) Verdict

**Built as decided** at HEAD. Differences:
- The keepalive bound in `keepalives_stay_small_without_dtx` is the channel's per-frame budget (`bitrate / 8 / 50`: 160 B at 64 kbps, 800 B at 320 kbps). The note asked for "the largest measured, rounded up generously" (largest measured: 92 B and 436 B). The budget does match the bound that Change 4 states.
- The keepalive comment in `pipeline.rs:1438-1441` does not give the measured size (Where-and-how step 2 asked for it).
- The converted test no longer prints the −54 dBFS "quiet" frames (the note said to keep the printout).
- As first committed, `b68aef79` asserted `len <= 32` and FEATURES said "≤ 32 bytes". The follow-up's own measurement (45–46 B steady, 92 B first frame at 64 kbps) shows that assertion could not pass. `ea86a7a2` fixed both about 50 minutes later. See (g).

### (b) Rules

| Rule | Status | Where |
|---|---|---|
| 1. `OpusEncoder::new` sets DTX off; bitrate, complexity 5, in-band FEC and loss % unchanged | met | `crates/decibell-core/src/media/codec.rs:45-54` (`set_dtx(false)`, explicit, with its comment) |
| 2. No frame of 3 bytes or fewer from `encode` | met (tested for a held tone and for silence) | `studio_path_tests.rs:344-347`, `layout_rate_tests.rs:249-255`, `voice_sim_tests.rs:424-429` |
| 3. Steady 500 Hz at −12 dBFS over 10 s: above −17 dBFS in every second | met | `layout_rate_tests.rs:233-259` |
| 4. Keepalives, tail and talkspurt-end frames: same moments, flags and `encode_silence`; size measured and bounded | met (only a comment changed in the send block) | `pipeline.rs:1438-1447`; measured in the `ea86a7a2` message; bound at `voice_sim_tests.rs:409,424-429` |
| 5. Gate-open steady sound is coded at the channel's bitrate | met (follows from rule 1) | — |

Only one production `OpusEncoder::new` exists (`pipeline.rs:457`), so channels and DM calls both get the change. Studio's `new_studio` (`codec.rs:120`) and the stream encoder are untouched. Neither the core's nor Electron 0.9.4's receiver infers silence from packet size: both use `FLAG_SILENCE` (`jitter.rs`; `ev0.9.4:electron-client/native/src/media/pipeline.rs:1145`). The trap "older clients receive these frames unchanged in kind" holds.

### (c) Open point

The Studio Mode text "(Opus Audio, complexity 10, no DTX)" is left as it was, the recommended choice. It is still true.

### (d) Findings

No blocker, no should-fix.

- **minor**: `voice_sim_tests.rs:409`: the upper bound is the CBR budget of an average frame. It catches only a gross regression: a keepalive that grew to 700 B at 320 kbps would still pass. The doc comment (`:402-405`) says libopus "still codes digital silence small", yet the measured keepalive at 320 kbps is 365–366 B (about 46 % of the budget, about 0.73 KB/s while gated). FEATURES gives only the 64 kbps figure.
- **minor**: `pipeline.rs:1438-1441`: the measured size is not in the comment (Where-and-how step 2).

### (e) Tests

| Named by the note | Present | What it asserts | Gap |
|---|---|---|---|
| Rewrite `a_steady_tone_is_coded_as_background_noise` → `a_steady_tone_is_coded_as_it_is` | yes, `layout_rate_tests.rs:233` | steady and swung tones: second 0 `> −16 dB && tiny == 0`, seconds 1–9 `> −17 dB && tiny == 0` | none; fails with DTX on (the old test recorded `tiny >= 40`) |
| `a_held_tone_plays_as_sent` (sample-exact) | yes, `studio_path_tests.rs:338` | no voice frame ≤ 3 B; played run `assert_frames_eq` against `ring_ref` (libopus decode, 0 tolerance), plain and sealed; no short pulls; each second's 500 Hz level within 1 dB of second 0 | none; fails with DTX on (the size assertion and the 1 dB check) |
| `keepalives_stay_small_without_dtx` | yes, `voice_sim_tests.rs:406` | 20 `encode_silence` frames after 50 speech frames, each `> 3` and `≤ bitrate/8/50`, at 64 kbps and 320 kbps | the lower bound fails with DTX on (DTX after about 10 silent frames); the upper bound is weak (d) |

Edited expectations in existing tests (the commit touches 13 files):

1. `a_steady_tone_is_coded_as_background_noise` (`layout_rate_tests.rs`):
   - Second 0: was `at_tone > −16`, is `at_tone > −16 && tiny == 0`. Stricter.
   - Steady tone, seconds ≥ 1: was `at_tone < −35 && rms > −40 && tiny >= 40` (comfort noise), is `at_tone > −17 && tiny == 0`. Turning DTX off explains the change exactly, and it is what the note asked for.
   - Swung tone: unchanged.
2. `print_legacy_silence_frame_sizes` → `keepalives_stay_small_without_dtx` (`voice_sim_tests.rs`): was print-only (speech, −54 dBFS quiet and silence sizes, no assertion). Now it asserts `3 < len ≤ 32` (`b68aef79`), then `3 < len ≤ bitrate/8/50` (`ea86a7a2`). DTX off explains the lower bound. The 32 was written before measuring, and the measurement refuted it. The quiet printout was dropped.
3. Comment-only edits: `click_tests.rs:34-37`, `layout_rate_tests.rs:13-17` and `:73-75`, `decibell-harness/src/test_signals.rs:50-53`, `decibell-voice/src/selftests/spatial.rs:3-4` and `:234-235`. Signals unchanged, as the note asked.

No other test expectation changed. `studio_size_tests.rs`, `voice_sim_tests`' pacing tests, `jitter.rs` and `pipeline.rs` encoder tests are untouched (steady tones; they get easier).

### (f) Documents

- FEATURES 7.4 (`docs/FEATURES.md:129`): "without DTX … about 45–46 bytes at 64 kbps and bounded by the channel bitrate's per-frame budget". True at HEAD; it said "≤ 32 bytes" between the two commits.
- PARITY 7.4: `needs owner`, the three tests named, owner b1. PARITY 7.13: the renamed test.
- HANDOFF §6 a9: built; b1 step 10 added. ARCHITECTURE.md:529: "no DTX". audit2-c C-45 annotated.

### (g) Scope

- Nothing outside a9 in either commit.
- The follow-up changed one number of a test the same change introduced: `32` → `bitrate/8/50`, plus the FEATURES figure. The note's order was to measure first, then write the bound. `b68aef79` wrote the bound first. By the owner's own figures that test fails at 64 kbps, so "verification passed" cannot have held for `b68aef79` alone.
- The final bound is the note's Change 4 bound, not a loosened one. Re-measuring when libopus changes (Windows bundled build) is still advisable.

### (h) Unconfirmed

- That `b68aef79`'s test failed. This is inferred from the measured 45–46 B in the `ea86a7a2` message. Running it at `b68aef79` would confirm.
- Keepalive sizes with Windows' bundled libopus, and whether `studio_size_tests` still passes with DTX off (a minute of white noise at 320 kbps coded in full). The test runner confirms both.

---

## a10. Linux audio streams open at 48 kHz where offered (`226867e6`)

### (a) Verdict

**Built as decided**, with the note's recommended choices for all three open points.

### (b) Rules

| Rule | Status | Where |
|---|---|---|
| 1. Every Linux stream opens at 48 kHz when a range with the default's channels and format holds it, otherwise as cpal proposes; channels and format never change | met | `audio_device.rs:475-487` (`at_voice_rate`), used in `input_config` `:396-400` and `output_config` `:438-442`. Every builder goes through these: `:661` (voice and mic-test capture), `:1233` (voice out), `:1264` (stream out), `:1331` (mic-test loopback), `:1362` (cues). Attachments: `decibell-media/src/output.rs:80-84, 94-107` |
| 2. Windows and every non-Linux build unchanged | met | `#[cfg(target_os = "linux")]` on both `let` rebinds, both helpers and the test modules; elsewhere only a log branch that can't be taken (`rate == default_rate`) |
| 3. Log line gives both rates | met | `audio_device.rs:404-414`, `:446-453` ("… @ 48000Hz (default 44100Hz, …)") |
| 4. A 48 kHz device has no resampler in the engine; the 44.1 kHz code stays | met (no engine code changed; peers, capture chain and cues skip resampling at 48 kHz) | — |
| 5. Through the pulse plugin every stream opens at 48 kHz | met (the plugin's single continuous range, `vendor/cpal/src/host/alsa/mod.rs:385-386`) | — |

Other checks:

- A device that does not offer 48 kHz: no range of the same channels and format holds 48 kHz, so the default comes back unchanged (unit cases 2 and 3).
- A failing `supported_*_configs()` keeps the default (`Err(_) => cfg`).
- The 0-channel / 0-Hz guard still runs after the rebind. Both calls stay inside `DEVICE_OPEN` (`:659`) and reuse cpal's cached PCM handle (the same one `default_config` opened).
- `decibell-media`'s `rate()` and `open()` both go through `config()`, so they agree.
- When samples are produced, consumed or handed over: no code about callback sizes, rings or pacing changed. `preferred_buffer_frames(rate) = rate/25` keeps 40 ms. The callback holds 480 frames instead of 441 (10 ms either way). `low_water` and `prime` are derived from the observed pull. Only the opened rate differs.

### (c) Open points

| Open point | Choice taken |
|---|---|
| A 44.1 kHz-only device behind PipeWire | The plugin's range decides. Such a headset is opened at 48 kHz and resampled once by PipeWire. The owner's "stays as today" can't be met literally there; b1 step 9 was reworded so he hears it. |
| Attachment playback | Included (`decibell-media`). |
| Windows | Untouched. |

### (d) Findings

No blocker, no should-fix.

- **minor**: FEATURES 7.6 says every Linux stream "opens at 48 kHz, PipeWire's own rate, so nothing is resampled between the engine and the sound server". The code does this only "where offered". A raw ALSA device without 48 kHz, or a PipeWire graph configured to another rate, does not match the sentence. This is the note's suggested text.
- **minor**: no automated check that the shipped streams really open at 48 kHz. The unit tests cover only the pure helper. The only check through `input_config` / `output_config` is the hand-run ignored device test. The optional `voice-devices` sample-spec check (note, Tests) was not built.

### (e) Tests

| Named by the note | Present | What it asserts | Gap |
|---|---|---|---|
| Core `the_voice_rate_is_asked_for_where_the_range_holds_it` | yes, `audio_device.rs:1647` (Linux) | the note's five cases: continuous range → 48k; 44.1-only → default; 48k only in another channel count or format → default; 48k default → unchanged; matching range second → 48k (channels and format kept) | none for the helper |
| The same in `decibell-media` | yes, `output.rs:458` | the same five cases on its copy | — |
| Ignored `pulse_pcm_routes_playback_and_capture_without_env`, extended | yes, `audio_device.rs:1825, 1833, 1851-1870` | `sample_rate == 48000` for the playback and capture configs; `pactl list short` sample spec (column 4) contains `48000Hz` for both | run by hand only |
| Self-test sample-spec check (optional) | no | — | see (d) |
| Existing 44.1 / 48 kHz sample-exact suites | untouched | — | — |

No existing test expectation was edited (the ignored test only gained assertions).

### (f) Documents

- FEATURES 7.6: see (d).
- PARITY 7.6: `needs owner`, the unit tests named, owner b1, b12, c10. Fine.
- HANDOFF §6 a10: built, "awaits b1 / b7 / b10 / b11 / b12". b1 step 9 and b6 reworded.
- `output_rate_tests.rs` doc updated to the past tense.

### (g) Scope

Nothing outside a10. The log format changed in both config functions only to add the default rate.

### (h) Unconfirmed

- The rate range that cpal's "Default" device reports when it is the `pipewire` ALSA plugin rather than `pulse`. If it is not continuous or omits 48 kHz, "Default" stays at cpal's choice. The new log line "(default …Hz)" on a real session would show it.

---

## a6. "Ignore spatial position for Studio Mode" (`2c1b5576`)

### (a) Verdict

**Built with differences**: one should-fix defect in how the client tracks Studio senders across a moderator's move; the rest as decided. Every open point took the recommendation.

### (b) Rules

| Rule | Status | Where |
|---|---|---|
| 1. Setting, default on, saved; a profile without it reads on | met | `crates/decibell-core/src/config.rs:79-82` (`default_true`); `AppSettings::default()` is serde's (`:253-257`); tests `:810`, `:845`; engine initial `true` (`pipeline.rs:631`) |
| 2. Spatial Audio off: nothing changes | met in the ear (`spatial_wanted = cx.spatial_enabled && …`, `pipeline.rs:2075`). The stage hides a Studio peer even while Spatial Audio is off (`decibell-voice/src/spatial.rs:280-281`, not conditioned on `enabled`), as step 14 and the owner's words say | — |
| 3. Setting on: FLAG_STEREO sender played as with Spatial Audio off; mono placed as today; no node, tether, tab stop, Reset or footer entry; back at the saved or default place when Studio ends | met | `pipeline.rs:2073-2076` and `:2261-2264`; `spatial.rs:246-290, 309-350`; tethers, focus, Reset and readout all come from `drawn` |
| 4. Setting off: fold `(L+R)*0.5` after gain and fades, then placed as mono | met | `spatial.rs` (core) `:183-190`; called after `fade_out_frame` at `pipeline.rs:2259-2264` |
| 5. Setting switched while a Studio sender talks: fade-out, gap, fade-in; mono untouched; in a pause, at once | met | the change goes through the one `layout_step` (`peer.rs:263-283`); `apply_layout` resets the spatializer when leaving spatial |
| 6. Sender switches Studio Mode with Spatial and the setting on: one fade (format and placement at the same packet) | met | wanted spatial taken from `peek_next`, falling back to `decoder_stereo` (`pipeline.rs:2073-2075`), the same value `layout_step` uses |
| 7. `voice_user_studio_mode {uid, active}` on change and on the stale drop; no wire change | met | `pipeline.rs:1979-1981`, `:2017-2041`; `media/mod.rs:510-514`; `events.rs` payload, name and emit; `core_event.rs` variant; nothing in `proto/` |
| 8. Default arc over everyone | met | `spatial.rs:112-129` (`placed_peers` takes the full `uids`) |
| 9. A dragged node whose person enters Studio Mode: ends as a release | met | `spatial.rs:315-326` |

Resources:
- The event `String` is cloned only on a change.
- The fold allocates nothing.
- `remove_stale_peers` is the old sweep, extracted; `now.saturating_duration_since` is equivalent to `.elapsed()`.
- The stage notifies only when the set changes (`session.rs:234-239`).

### (c) Open points (all recommended choices taken)

| Open point | Choice taken |
|---|---|
| Default arc | Over everyone, hidden people included |
| Dragged node whose person enters Studio Mode | Saved at the release |
| Fold level | `(L + R) * 0.5` |
| The row | Settings → Audio, under Spatial Audio, only while Spatial Audio is on; the owner's title, the note's description |
| Footer when everyone is hidden | "People in Studio Mode are heard as they send, not placed" |
| Reset | Resets drawn people only |

### (d) Findings

**should fix: a moderator's move clears `studio_peers` while the engine keeps running.**
- What happens: `voice_force_notify` with "moved" calls `enter_channel` with a new key (`decibell-model/src/events/voice.rs:197`), and `VoiceSession::enter` clears `studio_peers` (`live/voice/session.rs:261-265`). The core does not restart the engine on a move: `rebind_voice_group` (`crates/decibell-core/src/api/voice.rs:802-848`) swaps only the MLS group, so `remote_peers` survives. A Studio sender whose `PeerAudio` already has `wire_stereo == true` is never reported again, because `set_wire_stereo` reports only changes (`pipeline.rs:1979-1981`).
- Who is affected: a sender moved along with us, or into our new channel, within the 5 s stale window, for example a moderator dragging two members one after the other.
- What the user meets: with the setting on, that person is drawn on the stage while heard unplaced. Dragging them changes nothing audible until they toggle Studio Mode or leave.
- Origin: the note's design ("clear it in `enter` when the channel changed") assumed every channel change restarts the engine.
- Fix options:
  - clear the set only when a new engine starts (join, call);
  - have the engine re-announce its current Studio peers on a move;
  - reset `wire_stereo` for every peer on a move.

**minor:**
- **Late event after our own switch.** `enter` clears the set before the core stops the old engine (`decibell-model/src/actions/voice.rs:126-127`, then `api/voice.rs:200`). The old engine's event bridge keeps forwarding queued events until its threads exit (`media/mod.rs:470-520`). A `PeerStudioMode(X, true)` from the old engine in that window leaves X in the set. If X later joins our new channel in mono, the fresh `PeerAudio` reports nothing: X stays hidden while heard placed. The window is milliseconds long.
- **Node flicker on a reordered packet.** A late mono packet among stereo ones flips `wire_stereo` (newest arrival). The client then gets false and true events and the node flickers for a frame. The test documents it (`pipeline.rs:3843-3852`).
- **Weak exact-switch test.** `the_studio_setting_switch_ends_as_if_the_path_had_started_that_way` (`layout_rate_tests.rs:780`) compares against a listener that only differs by the same flag, so an engine that ignored the setting entirely would pass it. The rule is held by `receive_path_with_spatial_audio_is_sample_exact` (ignore on → `ring_ref`) and by the `ring_spatial()` assertion in `a_studio_switch_with_spatial_audio_on_is_one_fade`.
- **Untested details.** No test that a switch in a pause is applied at once; none of the engine's initial `spatial_ignore_studio = true`; none of the hidden-drag release (Change 9); none of `connected_peers` wiring the hide predicate. The self-test `voice-spatial-studio` covers the last one live.
- **FEATURES 7.13** still says Reset "puts everyone back". With someone hidden it resets only drawn people (the open-point choice).

### (e) Tests

| Named by the note | Present | Asserts / gap |
|---|---|---|
| `spatializer_matches_the_reference_sample_for_sample`, stereo half | adapted, `spatial_path_tests.rs:145-157` | fold against `rf.step(m, m)`, 0 ULP |
| `receive_path_with_spatial_audio_is_sample_exact`, setting off and on, plain and sealed | yes, `:263-337` | off: the Studio peer equals the folded-and-placed reference; on: the Studio peer equals `ring_ref(…, true, gain)` (as with Spatial off). The mono peer is placed exactly in both runs. Fails with the setting ignored, or without the fold |
| `RateRx` / `Rx` / `Listener` `ignore_studio`, default false | yes | the old Studio-placed tests keep their meaning; the `ring_spatial` loop at `layout_rate_tests.rs:647` can't hang |
| `switching_the_studio_setting_is_clean_at_every_rate` | yes, `:737` | 48 and 44.1 kHz, both ways, talking and paused, steps 90–94: `assert_clean`; talker heard |
| `the_studio_setting_switch_ends_as_if_the_path_had_started_that_way` | yes, `:780` | exact both ears from 400 ms after the last switch (lag ≤ 4 steps); weak alone, see (d) |
| `the_studio_setting_leaves_mono_talkers_alone` | yes, `:810` | `switched.out == steady.out` exactly, at both rates |
| `a_studio_switch_with_spatial_audio_on_is_one_fade` | yes, `:833` | every `Closing` × gap × direction: clean, format switched, `ring_spatial == !studio`; sample-exact against a fresh listener for mono→Studio and Studio→mono |
| `a_peers_studio_mode_is_reported_once_per_change` | yes, `pipeline.rs:3802` | 10 mono / 10 stereo / 10 mono → exactly `[true, false]`; the reordered flip recorded; a stale Studio peer → `false`; a stale mono peer → nothing |
| `config.rs` default and missing field | yes, `:810`, `:845` | — |
| Golden: sample, `NOT_LISTENED`, `events.json` | yes | `golden_tests.rs` sample `(1002, true)`, `NOT_LISTENED` entry, one `events.json` entry |
| `voice_prefs_tests.rs`, both tests | extended | `SpatialIgnoreStudioMode` appended last: `(false)` for the saved profile, `(true)` for a new one |
| `spatial_tests.rs` `a_studio_sender_is_reported_and_forgotten` | yes | `uid 0` ignored; reported and cleared; same-channel `enter` keeps the set, a switch, a disconnect and a call clear it. It asserts the behaviour that causes the should-fix: a changed key always clears |
| `decibell-voice` `hidden_studio_peers_are_left_off_the_stage_without_moving_others` | yes, `spatial.rs:815` | others keep exact places when one is hidden; fails if the arc were computed over drawn people only |
| `decibell-settings` row drawn only while Spatial Audio is on | via the self-test `voice-spatial` (`selftests/spatial.rs:394-411`) | the unit test `shown_tracks_spatial_ignore_studio_mode` only checks `Shown` |
| Self-test `voice-spatial-studio` | yes, `selftests/spatial.rs:467-618` | Setting on: no node, footer text, ears ≥ 20 dB apart at the played level ±3 dB. Off: node drawn, both tones in both ears within 4 dB, right ≥ 6 dB louder. On again: the same as the first step. Uses perf3 and perf4 on null sinks |

The count of routed events (`decibell-model/src/events/tests.rs:1031`) went 90 → 91 in a6, with its comment, and is 92 at HEAD after a19's `membership_removed`. The `core_events!` macro at HEAD has 92 variants, so the count is right. `events/users.rs` lists the new variant and `events/mod.rs` routes it.

No wire change: the event is derived from `FLAG_STEREO`, which every Studio packet already carries, keepalives and the muted / no-mic keepalives included (`pipeline.rs:1271`, `:1311`, `:283`). `proto/` is untouched.

### (f) Documents

- FEATURES 7.12, 7.13 and 9.5 follow the note's text. One inaccuracy: 7.13's Reset sentence, see (d).
- PARITY 7.12 and 7.13: `needs owner`, naming b5 and b6. PARITY 9.5: `needs owner`, naming b11 only. The new switch's listening step is b6, named in 7.13.
- HANDOFF §6 a6: built. The b5 sentence and the b6 step were added.
- audit2-c C-33: answered by the owner and built.
- The `core_event.rs` doc line was added.

### (g) Scope

Changes outside the note's own list, each justified by it:
- `switch_studio` was split into `switch_studio_spatial`; the old callers pass `spatial = false`, so their behaviour is unchanged.
- `ring_ref` moved to `voice_test_support.rs`.
- `AMPLITUDE` in `selftests/studio.rs` became `pub(super)`.
- The existing self-test `voice-spatial` gained two probe checks; nothing loosened.
- Existing reference expectations changed only where the decision changes the sound: the Studio peer's spatial reference is now the folded one (`spatial_path_tests.rs`), and the event count went 90 → 91.

### (h) Unconfirmed

- How often a moderator's move carries a Studio sender along within 5 s in practice. A two-account move test would show it: B in Studio Mode, A and B moved to another channel one after the other, then check whether B's node appears on A's stage.
- Whether GPUI coalesces the flicker from a reordered packet before it is drawn. Watching the stage while a lossy, reordering link carries a Studio switch would show it.
