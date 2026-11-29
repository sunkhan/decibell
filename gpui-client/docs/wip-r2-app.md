# Round 2, app / settings / shell (§9): what is left

Rows 9.1–9.10, 9.12 and 9.13 are `done` (slice A, and slice B on `wip/r2-app-b`). Slice B's batch was run by
the coordinator on a no-LTO build (2026-11-29): 11 self-tests passed, `release_e2e.py` 24 / 24 and
decibell-model's unit tests 228 / 228. 9.11 (auto-update) and 9.14 (crash reports) are `needs owner`: what
only the owner can do is in their rows.

## Open: `release_e2e.py` in the release workflow's Linux job

Nothing has been added to `.github/workflows/gpui-release.yml`, and it hasn't been tried, not even locally
under software rendering.

**The case for it.** GPUI's first window accepts software adapters (`create_context_and_surface(…, false)`
in `gpui_wgpu`), so Xvfb with Mesa's lavapipe (`mesa-vulkan-drivers`) or llvmpipe GL should render. Its fakes
are loopback only.

**What the job needs:**
- packages: `xvfb`, `dbus` (for `dbus-run-session`) and openssl 3 (Ubuntu 24.04 has it);
- a second build with `--features dev-local`, since the control pipe the updater cases use is dev-local only;
- that build placed after the packages are made, because it overwrites `target/release/decibell`;
- the step: `xvfb-run -a python3 -I packaging/tests/release_e2e.py --binary target/release/decibell`.

**The cost to measure:** that second build (the feature crates rebuilt with other features, then the link)
plus about two minutes of tests.

**Next step:** one local run under llvmpipe (`VK_ICD_FILENAMES` set to an empty file,
`__EGL_VENDOR_LIBRARY_FILENAMES` set to Mesa's, in `xvfb-run -a`, under the self-test lock), then the step,
for the coordinator to push and read in a dry run.
