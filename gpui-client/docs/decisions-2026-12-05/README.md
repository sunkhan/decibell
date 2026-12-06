# The owner's decisions of 2026-12-05: how to build each one

On 2026-12-05 the owner answered the audit's open decisions (`gpui-client/HANDOFF.md` §6 (a) has each answer
with his words). This folder says, for every answer that needs building, **what must change, where, and how**,
so that it can be implemented by him (or by a coding tool that has never seen this repository) and reviewed
afterwards.

The notes were written by reading the code at `gpui-client` head `0836a57e`. Nothing was built or run for
them: where a number comes from reading and not from a measurement, the note says so. Every file and line they
cite was checked to exist; line numbers drift as the code changes, so trust the function names over the numbers.

**State (2026-12-06):** everything in this folder is built: by the owner on 2026-12-05 (23 commits,
`41e640aa..8b96259a`), then reviewed, and what the review found fixed on 2026-12-06. `REVIEW.md` has the result
per decision, what was run, and what was fixed; the notes below are kept as written before the build (two
numbers of a11 (part 2) changed in the fixes: the resend dedupe is 40 ms and a frame's tail counts as quiet
after 65 ms). One decision was done before and is not here: a14 (a picture too large to show, `29e3fe03`).

## Before you start (also for a tool that doesn't know this repository)

1. `git pull` on branch `gpui-client`. Read `CLAUDE.md` first: every standing decision in it applies, and its
   entry "Native client: the owner's answers of 2026-12-05" is the short form of what is built here.
2. Rules that bite in this work (each note's **Traps** names the ones that apply):
   - **Audio:** never stop, pause or restart capture, processing, the mixer or a device stream to save
     anything, and never change when samples are produced, consumed or handed to a device. A change that can
     alter what is heard needs a **sample-exact test in the same commit**, and then the owner's listening test.
   - **Resources:** no polling timers, no frames drawn while nothing changes, no allocation or copy per frame
     or per packet on a hot path.
   - **No wire or server change** (`proto/`, `src/`), except a19, which the owner allowed.
   - Protocol, media and crypto stay in `crates/decibell-core`. Dates, times and counts go through
     `decibell_model::regional`. Never copy from Zed's crates (GPL); GPUI is the patched copy in
     `gpui-client/vendor/gpui-src`.
   - Windows code must keep compiling. Tests use the local stack and the test accounts only (alice, bob,
     carol, dave, erin, perf1 to perf5), never `try1` / `try2` and never the live servers.
3. One decision per commit (or a short series), with its id in the subject ("a9: …", "T-6: …"), and its
   documents in the same commit: each note's **Documents** says which rows of `docs/FEATURES.md` and
   `gpui-client/PARITY.md` and which item of `gpui-client/HANDOFF.md` §6 to change.

## The checks to run before pushing

All in `gpui-client/` unless said otherwise. On the owner's desktop, heavy commands go through
`tools/heavy.sh <command>` (it queues builds and caps their memory).

```sh
# 1. The four build configurations
cargo check --locked --workspace --all-targets
cargo check --locked -p decibell-app --features capture --all-targets
cargo check --locked -p decibell-app --features dev-local --all-targets
cargo check --locked -p decibell-app --no-default-features --features ship --release --all-targets
# 2. The linter, warnings as errors
cargo clippy --locked --workspace --all-targets -- -D warnings
# 3. The tests
cargo test --locked --workspace --no-fail-fast
# ...and, after any change under crates/decibell-core (run in crates/decibell-core):
PKG_CONFIG_PATH="$PWD/../../gpui-client/vendor/ffmpeg/lib/pkgconfig" cargo test --locked --lib
# 4. Windows still compiles (type-check on Linux)
tools/win-check.sh
# 5. Self-tests: build the test binary, then run the tests the note names (and any new one three times)
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
  cargo build --locked --release -p decibell-app -p decibell-model \
  --features decibell-app/dev-local,decibell-model/local-central --bin decibell --bin decibell-headless
tools/selftest.sh --private-display --bin target-nolto/release/decibell <names…>
```

Most self-tests need the local stack: `tools/dev/local-stack.sh up` from the repository root (`status`, `down`;
never `reset` or `seed`). Self-tests run on a private off-screen display with `--private-display`; never start
a compositor by hand. A few tests need the real desktop (the list `REAL_DISPLAY` in `tools/selftest.sh`).
a19 also needs central's own suite and its two sanitizer runs (`src/server/tests/README.md`).

## The decisions

"Sound" means the change can alter what is heard, so the audio rule applies in full.

| Id | What | Note | Size | Sound |
|---|---|---|---|---|
| a1 | Toasts in the middle view; "New sign-in" as a banner | `toasts-themes-pictures.md` | large | no |
| a2 | The voice grid reserves a people tile and a "+N streams" tile | `voice-interface.md` | medium | no |
| a3 | Studio Mode's three dimmed switches take no clicks | `voice-interface.md` | small | no |
| a4 | No "You're muted" bubble in fullscreen without Speak | `voice-interface.md` | small | no |
| a5 | Clipping: the tooltip and FEATURES say what is counted | `voice-interface.md` | small | no |
| a6 | Setting "Ignore spatial position for Studio Mode" | `voice-sound.md` | medium | **yes** |
| a7 | Automatic sensitivity: the texts, not the gate | `voice-interface.md` | small | no |
| a9 | Opus DTX off in normal voice | `voice-sound.md` | small | **yes** |
| a10 | Linux audio streams open at 48 kHz | `voice-sound.md` | small | **yes** |
| a11 (1) | Loss-recovery parity inside the bitrate chosen in Go Live | `streams-and-updates.md` | small | no |
| a11 (2) | Senders serve viewers' NACKs | `streams-and-updates.md` | large | no |
| a12 | A note when 4K at 120 fps is picked | `streams-and-updates.md` | small | no |
| a15 | The last few large animations stay encoded (32 MiB) | `toasts-themes-pictures.md` | medium | no |
| a19 | `MEMBERSHIP_REMOVED` push from central | `central-push.md` | medium | no |
| a22 T-6 | Matinee's slider and threshold tracks | `toasts-themes-pictures.md` | small | no |
| a22 T-9 | Your name on its own line in voice | `voice-interface.md` | small | no |
| a22 T-10 | Message text breaks between words | `toasts-themes-pictures.md` | small | no |
| a22 T-11 | The real version on the sign-in page | `toasts-themes-pictures.md` | small | no |
| a22 T-12 | Nocturne's info toast colour | `toasts-themes-pictures.md` | small | no |
| a22 T-14 | Remove the DARK / LIGHT badges | `toasts-themes-pictures.md` | small | no |
| a24 (9) | The update check repeats every 6 hours | `streams-and-updates.md` | small | no |

Each section has the same parts: **Decided**, **Today**, **Change**, **Where and how**, **Tests**,
**Documents**, **Traps**, **Open points**, **Size**.

## What the reading turned up that the owner should know first

These change what a decision delivers. Each is an open point in its note with a recommendation.

1. **a1: the toasts' height barely changes.** The middle view's content starts where toasts already sit (about
   159 px from the top), so moving them into the middle view shifts them sideways and makes them follow the
   banners, but they will cover much the same controls of Settings and dialogs as today. **Answered by the
   owner the same day: accepted** ("Okay, just let the toasts cover for 5 seconds for now. We can change it
   later if needed."). Build a1 as its note says; toasts get no other place while a dialog is open.
2. **a10: a device that offers only 44.1 kHz can't be recognised.** Through the sound library's route every
   device accepts 48 kHz, so "stays as today" for such a device can't be kept literally without asking the
   sound server for the device's rate at every open. Recommended: 48 kHz everywhere; such a device is then
   resampled once, by PipeWire.
3. **a11 (2): serving NACKs alone changes nothing visible.** At 60 and 120 fps a viewer gives a gap up after
   25 ms, before its NACK goes out at 40 ms. The note therefore also changes the viewer's timing. The relay
   already routes NACKs to the streamer, so no server change is needed.
4. **a19: the push alone doesn't close the race.** The second device re-adds the membership from its own
   connect loops, and its sign-in may already be under way when the push arrives. The note adds a rule per
   connection state, one of them a design of its own (quietly leaving a connection the client opened by itself
   less than 10 s before). One case stays open: a device cut off from central when the push is sent.
5. **a6: the client can't tell today who is in Studio Mode.** The note adds a core event for it (no wire change).
6. **Sign-out clears no picture cache today**: `Pictures::clear` is never called by the app. a15's note wires it.

## Shared touchpoints

- The test that counts routed core events (`gpui-client/crates/decibell-model/src/events/tests.rs`, 90 today)
  goes up by one for a6's new event and by one for a19's: 91, then 92, whichever lands second.
- `gpui-client/crates/decibell-settings/src/tabs/audio.rs` is edited by a3, a5 (if its text lives there), a6
  and a7; `decibell-ui/src/toast.rs` by a1 and T-12. Land those one after another, not side by side.
- `gpui-client/PARITY.md` marks every row these hold as `partial` with what is missing: take the item out of
  **Missing** when it is built and tested, and set the row back to `done` or `needs owner` by the rule in that
  file's header.

## A sensible order

1. The small ones that only change text or looks: T-11, T-14, a5, a7, a3, a4, T-6, a12, a24 (9).
2. The medium interface ones: T-10, T-12 (a capture to the owner first), T-9, a2, a15, a1.
3. Sound, one at a time, each followed by its listening test: a9, a10, a6.
4. Streams: a11 (1), then a11 (2), then the two-machine test under loss.
5. a19, with central's suite and sanitizers; central is rebuilt on the server afterwards.

## Review

Say which commits hold which decision. Each is then read against its note and the decision's words, the
checks above are run on it, the self-tests the note names are run, and the result is reported per decision:
built as decided, or what differs. A sound change still counts as done only after the owner's own listening
test (`gpui-client/HANDOFF.md` §6 (b)).
