# Round 2, app / settings / shell (§9): slice B, where it stopped (2026-11-28)

Branch `wip/r2-app-b` (from `bd662c6e`), worktree `.worktrees/r2-app`. Slice A (rows 9.1–9.6) is landed.
Slice B (rows 9.7, 9.8, 9.9, 9.10, 9.12, 9.13): the code and the tests are written and committed, and
`cargo check -p decibell-app --features dev-local --tests` passes. **No self-test of slice B has run.**
No release build finished. PARITY rows 9.7–9.13 are **not updated yet**: their Status / Evidence text is
drafted in `~/.cache/decibell-dev/scratch/r2-app/parity_rows_b.py` (run it on `PARITY.md` once the tests
pass, correcting what they show).

## What is written (by commit)

- `f3ab3018` 9.7–9.9:
  - Network's custom boxes get Chromium's number-input spin button (`TextField::trailing`; repeats from
    500 ms every 150 ms) and wheel stepping while focused.
  - Unit test `a_cap_changed_mid_transfer_applies_at_once` (decibell-attachments): passed.
  - Unit test `a_refused_codec_switch_rolls_back_with_a_toast` (decibell-model): the last commit fixes it
    (it read the switch after the rollback); not rerun.
  - `settings-codecs` (new).
  - `settings-close-ways` clicks About's Open release page / Restart.
  - Dev control commands `update-release-page` / `update-restart`. With the control pipe, URLs are printed
    as `decibell: open-external <url>` instead of opened.
  - `release_e2e.py`: case 6 asks for the release page; new case 7b uses About's Restart.
- `dc8f7285` 9.10, 9.13:
  - `probes::enable_for_selftest`, and the rail's labels recorded as `rail-label:<probe>`.
  - `server-settings-narrow` now covers user and Channel Settings and the rail labels on hover and on
    keyboard focus.
  - `server-settings-leave-shake` (new): Esc, the backdrop, ✕ and another tab each shake.
  - `window-state`: X11 phase "min" (WM_NORMAL_HINTS less _GTK_FRAME_EXTENTS = 800 × 600 at scale 1).
  - `attention`: a third call with the window focused (winctl activate): no request.
- `62803acc` 9.12: `servers-join-link`, the dialog with central down (`InviteResolve::replace_resolver`)
  and with an authentication refusal.

## To run

- **Binaries** (no LTO, as the coordinator asked):
  `CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto tools/heavy.sh cargo build --release -p decibell-app -p decibell-model --features decibell-app/dev-local,decibell-model/local-central --bin decibell --bin decibell-headless`
- **Self-tests**, one batch:
  `tools/selftest.sh --bin target-nolto/release/decibell settings-network-caps settings-network-leave settings-codecs settings-close-ways server-settings-narrow server-settings-leave-shake window-state attention servers-join-link kit-modal settings-open`
  (the last two are regression checks for the TextField and settings-frame changes).
- **Unit tests:** `cargo test -p decibell-model --lib` (the codec rollback test); decibell-attachments
  passed.
- **The release tests need running** (the updater cases changed), under the self-test lock:
  `python3 -I packaging/tests/release_e2e.py --binary target-nolto/release/decibell`. Expect 24 cases:
  "About's Open release page opens the feed's release page" and "About's Restart … --apply-update".
- **Final checks** (the coordinator's list):
  - the three `cargo check --locked` configurations;
  - clippy and unit tests of decibell-ui, -settings, -server-settings, -servers, -platform, -harness,
    -model, -attachments, -app;
  - `check-ship.sh` (the probes and `TextField::trailing` reach the ship build).

## Not done

- **`release_e2e.py` in CI:** nothing added to `gpui-release.yml`.
  - The case for it: GPUI's first window accepts software adapters (`create_context_and_surface(…, false)`),
    so Xvfb with lavapipe (`mesa-vulkan-drivers`) or llvmpipe GL should render.
  - What it needs: `xvfb`, `dbus`, openssl 3; a second build with `--features dev-local` (the control pipe
    is dev-local only), run after the packages are made.
  - Not tried here, not even locally with llvmpipe (`VK_ICD_FILENAMES` empty,
    `__EGL_VENDOR_LIBRARY_FILENAMES` = Mesa's, `xvfb-run -a`). That local run is the next step before
    proposing it.
- PARITY 9.7–9.13, and the HANDOFF note for the rows.
