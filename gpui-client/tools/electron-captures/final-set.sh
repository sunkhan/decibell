#!/usr/bin/env bash
# The capture set in the four themes, Nocturne and Matinee beside Electron's (docs/captures.md):
#   tools/electron-captures/final-set.sh [<work dir>]     (from gpui-client/; default ~/.cache/decibell-dev/captures)
# Needs the capture binary (DECIBELL_CAPTURE, default target-nolto/release/decibell-capture, built with
#   CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
#     tools/heavy.sh cargo build --release -p decibell-app --features capture --bin decibell-capture)
# The native side is drawn headless (GPUI's test platform, the real renderer into an offscreen texture):
# no display server, nothing on any screen. Writes <work>/native, <work>/final (index.html, table.md,
# the pairs) and docs/captures/<screen>-<theme>.jpg.
#
# Electron's side is the released 0.9.4's renderer (Electron is abandoned): its captures are kept in
# <work>/electron and reused. With ELECTRON_PAGES=<page,page,…> those pages are (re)captured first, in
# Nocturne and Matinee, from this tree's electron-client/src (which is 0.9.4's: link electron-client/
# node_modules and copy twemoji-data.json from ~/.cache/decibell-dev/electron-baseline, README). The
# harness draws offscreen, but Electron still opens a display connection: it is given only a private
# compositor's (ELECTRON_WAYLAND_DISPLAY, e.g. wl-decibell-test; never the desktop's), under the
# self-test lock.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
GPUI="$(cd "$HERE/../.." && pwd -P)"
WORK="${1:-$HOME/.cache/decibell-dev/captures}"
CAPTURE="${DECIBELL_CAPTURE:-$GPUI/target-nolto/release/decibell-capture}"
SCREENS="$(node "$HERE/final-set.mjs" --list)"

if [[ -n "${ELECTRON_PAGES:-}" ]]; then
  : "${ELECTRON_WAYLAND_DISPLAY:?ELECTRON_PAGES needs ELECTRON_WAYLAND_DISPLAY: a private compositor's socket, never the desktop's}"
  [[ -S "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/$ELECTRON_WAYLAND_DISPLAY" ]] || { echo "final-set: no compositor on $ELECTRON_WAYLAND_DISPLAY" >&2; exit 1; }
  mkdir -p "$WORK/electron"
  # Grayscale text, as GPUI draws it (README, gotchas).
  flock --close "$HOME/.cache/decibell-dev/selftest.lock" env -u DISPLAY WAYLAND_DISPLAY="$ELECTRON_WAYLAND_DISPLAY" \
    ELECTRON_OZONE_PLATFORM_HINT=wayland CAPTURE_GRAYSCALE_TEXT=1 \
    "$HERE/run.sh" --pages "$ELECTRON_PAGES" --themes nocturne,matinee --out "$WORK/electron" >/dev/null
fi

rm -rf "$WORK/native"
mkdir -p "$WORK/native"
# Native: every feature's panes in the shell, as the app draws them (--app); a throwaway profile.
profile="$(mktemp -d)"
trap 'rm -rf "$profile"' EXIT
for s in $SCREENS; do
  DECIBELL_USER_DATA_DIR="$profile" "$CAPTURE" --app --screen "$s" --all-themes --out-dir "$WORK/native" >/dev/null
done
node "$HERE/final-set.mjs" --native "$WORK/native" --electron "$WORK/electron" --out "$WORK/final" --jpegs "$GPUI/docs/captures"
