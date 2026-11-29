#!/usr/bin/env bash
# The final phase's quiet-desktop part: the GPU driver's share, the Electron and native baselines, the
# two-stream runs, the comparison table, then every self-test once. About two hours; the desktop must stay
# untouched and unlocked: a locked screen draws no frames and the self-tests fail. The owner says when to run
# it and turns automatic locking off himself for it (2026-11-29: he declined `kde-inhibit`). Everything is
# logged to $R/quiet.log; run it detached.
#
#   tools/final-quiet.sh        (R=<dir> for the logs, SHIP=<unpacked tarball of the ship build>)
set -uo pipefail
R=${R:-$HOME/.cache/decibell-dev/scratch/final}
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
P=$ROOT/tools/perf
SHIP=${SHIP:-$(ls -d "$R"/packages/unpacked/decibell-*-linux-x86_64 2>/dev/null | tail -1)}   # packaging/linux/package.sh --kinds tarball, unpacked
cd "$ROOT"
exec >"$R/quiet.log" 2>&1
echo "== start $(date '+%F %H:%M')  head $(git log --oneline -1 | cut -c1-60)  load $(cut -d' ' -f1-3 /proc/loadavg)"
tools/dev/local-stack.sh status >/dev/null 2>&1 || tools/dev/local-stack.sh up | tail -1

echo "== the GPU driver's share: a minimal Vulkan window (vkcube) on the same driver  $(date +%H:%M)"
rm -rf "$R/vkcube"; mkdir -p "$R/vkcube"
setsid vkcube >/dev/null 2>&1 & vk=$!
sleep 3
"$P/measure.sh" --pid "$vk" --settle 10 --duration 30 --interval 1 --label "vkcube: the driver's share" --out "$R/vkcube" --quiet 2>&1 | tail -3
kill "$vk" 2>/dev/null; wait "$vk" 2>/dev/null
DRIVER=$(python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1]))["summary"]; print(round(s["private_mb"]["mean"],1))' "$R/vkcube/summary.json" 2>/dev/null || true)
echo "vkcube private memory: ${DRIVER:-not measured} MB"

for step in "electron all" "gpui all" "electron watch-2 --streamers perf4,perf5" "gpui watch-2 --streamers perf4,perf5"; do
  echo "== scenarios.sh $step  $(date +%H:%M)  load $(cut -d' ' -f1 /proc/loadavg)"
  "$P/scenarios.sh" $step 2>&1 | tail -25
  echo "rc=${PIPESTATUS[0]}"
done
echo "== compare  $(date +%H:%M)"
"$P/scenarios.sh" compare --ship "$SHIP" ${DRIVER:+--driver-mb "$DRIVER"} 2>&1 | tail -60
echo "rc=${PIPESTATUS[0]}"
echo "left behind: null sinks $(pactl list short modules 2>/dev/null | grep -c decibell)"

echo "== every self-test once  $(date +%H:%M)"
cd "$ROOT/gpui-client"
tools/selftest.sh --keep-logs "$R/selftests" --all >"$R/selftests.log" 2>&1
echo "rc=$?  $(tail -1 "$R/selftests.log" | cut -c1-400)"
echo "== done $(date '+%F %H:%M')"
