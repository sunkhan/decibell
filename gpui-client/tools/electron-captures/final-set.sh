#!/usr/bin/env bash
# The main screens beside Electron's in all seven themes (docs/captures.md):
#   tools/electron-captures/final-set.sh [<work dir>]     (from gpui-client/; default ~/.cache/decibell-dev/captures)
# Needs the capture binary (DECIBELL_CAPTURE, default target-nolto/release/decibell-capture, built with
#   CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=target-nolto \
#     tools/heavy.sh cargo build --release -p decibell-app --features capture --bin decibell-capture)
# and the content pictures of the Electron pages (README, "content pages"). Writes <work>/native,
# <work>/electron, <work>/final (index.html, table.md, the pairs) and docs/captures/<screen>.jpg.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
GPUI="$(cd "$HERE/../.." && pwd -P)"
WORK="${1:-$HOME/.cache/decibell-dev/captures}"
CAPTURE="${DECIBELL_CAPTURE:-$GPUI/target-nolto/release/decibell-capture}"
SCREENS="auth auth-register main-home dm-plain main-server voice-stage-4 voice-focus call-stage settings-appearance settings-account server-settings-overview server-settings-roles search-results profile-popup image-viewer"

rm -rf "$WORK/native" "$WORK/electron"
mkdir -p "$WORK/native" "$WORK/electron"
# Native: every feature's panes in the shell, as the app draws them (--app).
for s in $SCREENS; do
  "$CAPTURE" --app --screen "$s" --all-themes --out-dir "$WORK/native" >/dev/null
done
# Electron: grayscale text, as GPUI draws it (README, gotchas).
CAPTURE_GRAYSCALE_TEXT=1 "$HERE/run.sh" --pages "$(echo $SCREENS | tr ' ' ',')" --out "$WORK/electron" >/dev/null
node "$HERE/final-set.mjs" --native "$WORK/native" --electron "$WORK/electron" --out "$WORK/final" --sheets "$GPUI/docs/captures"
